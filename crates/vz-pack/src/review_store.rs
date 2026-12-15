//! Private, append-only review generations. This storage is not a sanitizer or
//! a listing entry point: certification and transfer gates are separate.
//! No private binding, receipt, or source name belongs in delivered payloads.
#[cfg(any(test, all(debug_assertions, feature = "listing-preview-harness")))]
pub(crate) fn transfer_fault_enabled(
    harness_compiled: bool,
    debug_assertions: bool,
    var: Option<&std::ffi::OsStr>,
) -> bool {
    harness_compiled && debug_assertions && var.is_some()
}

use crate::{
    listing_policy::{ListingError, ListingPolicy, PolicyLease},
    review::{ListingReview, Sha256, StagedArtifact},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256 as Hasher};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[cfg(target_os = "macos")]
mod macos;

pub(crate) const MAX_FILES: usize = 50_000;
pub(crate) const MAX_BYTES: u64 = 2_000_000_000;
const MAX_RECORD_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileHash {
    size: u64,
    sha256: Sha256,
}

/// Complete tree commitments include names and additions/deletions, not mtimes.
/// Capture while the caller holds its index read/write fence. The store rechecks
/// on acceptance and transfer; it never mutates or recovers the source/index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewBinding {
    source: PathBuf,
    index: PathBuf,
    source_files: BTreeMap<String, FileHash>,
    index_files: BTreeMap<String, FileHash>,
    recipe: PathBuf,
    recipe_file: FileHash,
    recipe_sha256: Sha256,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selection: Option<NativeSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index_binding: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeSelection {
    library: PathBuf,
    index: PathBuf,
    pointer: Option<FileHash>,
}

impl NativeSelection {
    fn capture(library: &Path, check: &dyn Fn() -> Result<()>) -> Result<Self> {
        check()?;
        ensure!(
            !vz_core::active_index::needs_pointer_repair(library),
            ListingError::StaleGeneration
        );
        let pointer = library.join("active-index.json");
        Ok(Self {
            library: plain_directory(library)?,
            index: plain_directory(&vz_core::active_index::resolve_state(library))?,
            pointer: if pointer.try_exists()? {
                Some(hash_file_checked(&pointer, check)?)
            } else {
                None
            },
        })
    }
}

/// Read-only live native state fence. Does not open SQLite, run recovery or
/// load models. Library selection and the selected writer are fenced across
/// capture/accept/transfer. External source changes are still hash checked.
pub struct NativeIndexFence {
    selection: NativeSelection,
    _selection: vz_core::active_index::SelectionFence,
    writer: File,
}

pub(crate) struct CandidateDocument {
    pub doc: vz_core::pipeline::Document,
    pub indexed: bool,
    pub indexing_reason: Option<String>,
}

impl NativeIndexFence {
    pub(crate) fn candidate_documents(
        library: &Path,
        source: &Path,
    ) -> Result<Vec<CandidateDocument>> {
        let fence = Self::acquire(library)?;
        fence.check_source(source)?;
        let index = &fence.selection.index;
        let binding = ReviewBinding::capture_version(
            source,
            index,
            &index.join("recipe.json"),
            Some(fence.selection.clone()),
            Some(2),
        )?;
        let candidates =
            review_candidates(&binding, vz_core::storage::State::review_documents(index)?)?;
        let paths: Vec<_> = candidates
            .iter()
            .filter(|(_, indexed)| !indexed)
            .map(|(doc, _)| PathBuf::from(&doc.path))
            .collect();
        let reasons = vz_core::storage::State::review_failure_reasons(index, &paths)?;
        Ok(candidates
            .into_iter()
            .map(|(doc, indexed)| {
                let indexing_reason = reasons.get(Path::new(&doc.path)).cloned();
                CandidateDocument {
                    doc,
                    indexed,
                    indexing_reason,
                }
            })
            .collect())
    }

    fn check_source(&self, source: &Path) -> Result<()> {
        let index = &self.selection.index;
        if index.join("state.sqlite").is_file() {
            if let Some(selected) = vz_core::storage::State::review_selected_folder(index)? {
                ensure!(
                    source.canonicalize()? == selected,
                    ListingError::StaleGeneration
                );
            }
        }
        Ok(())
    }

    fn acquire(library: &Path) -> Result<Self> {
        Self::acquire_mode(library, false, &|| Ok(()))
    }
    fn acquire_mode(
        library: &Path,
        existing: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        plain_directory(library)?;
        let selection = if existing {
            check_regular(&library.join("index-selection.lock"))?;
            vz_core::active_index::existing_selection_fence(library)?
        } else {
            vz_core::active_index::selection_fence(library, false)?
        };
        let snapshot = NativeSelection::capture(library, check)?;
        let lock_path = snapshot.index.join("writer.lock");
        check_regular(&lock_path)?;
        let writer = OpenOptions::new().read(true).open(lock_path)?;
        fs2::FileExt::try_lock_shared(&writer)
            .context("native index is in use; retry after indexing/search")?;
        ensure!(
            NativeSelection::capture(library, check)? == snapshot,
            ListingError::StaleGeneration
        );
        Ok(Self {
            selection: snapshot,
            _selection: selection,
            writer,
        })
    }
}

/// Enumerate the captured source tree without adding failed documents to search.
/// The same binding and writer fence govern both candidate display and rebuild.
pub(crate) fn review_candidates(
    binding: &ReviewBinding,
    indexed: Vec<vz_core::pipeline::Document>,
) -> Result<Vec<(vz_core::pipeline::Document, bool)>> {
    let mut result: Vec<_> = indexed.into_iter().map(|doc| (doc, true)).collect();
    let indexed_paths: std::collections::BTreeSet<_> = result
        .iter()
        .map(|(doc, _)| PathBuf::from(&doc.path))
        .collect();
    for (relative, file) in &binding.source_files {
        let kind = Path::new(relative)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ![
            "pdf", "docx", "xlsx", "pptx", "txt", "md", "markdown", "html", "htm",
        ]
        .contains(&kind.as_str())
        {
            continue;
        }
        // Joining onto the native root supplies native separators.
        let path = binding.source.join(relative);
        if indexed_paths.contains(&path) {
            continue;
        }
        let path = path.to_str().context("UTF-8 source")?.to_owned();
        result.push((
            vz_core::pipeline::Document {
                doc_id: vz_core::pipeline::sha256(path.as_bytes()),
                path,
                sha256: file.sha256.clone().into(),
                bytes: file.size,
                pages: 0,
                kind,
                needs_ocr_pages: vec![],
                chunks: vec![],
            },
            false,
        ));
    }
    anyhow::ensure!(result.len() <= MAX_FILES, "review document limit");
    Ok(result)
}

impl Drop for NativeIndexFence {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.writer);
    }
}

impl ReviewBinding {
    pub fn capture(source: &Path, index: &Path, recipe: &Path) -> Result<Self> {
        Self::capture_version(source, index, recipe, None, Some(2))
    }
    fn capture_version(
        source: &Path,
        index: &Path,
        recipe: &Path,
        selection: Option<NativeSelection>,
        version: Option<u8>,
    ) -> Result<Self> {
        Self::capture_checked(source, index, recipe, selection, version, &|| Ok(()))
    }
    fn capture_checked(
        source: &Path,
        index: &Path,
        recipe: &Path,
        selection: Option<NativeSelection>,
        version: Option<u8>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        ensure!(
            version.is_none() || version == Some(2),
            "unknown index binding"
        );
        let index_files = if version == Some(2) {
            index_tree(
                index,
                selection.as_ref().is_some_and(|s| s.library == s.index),
                check,
            )?
        } else {
            tree_checked(index, check)?
        };
        Ok(Self {
            source: plain_directory(source)?,
            index: plain_directory(index)?,
            source_files: tree_checked(source, check)?,
            index_files,
            index_binding: version,
            recipe: fs::canonicalize(recipe)?,
            recipe_file: hash_file_checked(recipe, check)?,
            recipe_sha256: digest(&read_input_json::<serde_json::Value>(recipe)?)?,
            selection,
        })
    }
    fn revisions(&self) -> Result<(String, String)> {
        // In v2 the existing map's state.sqlite entry commits to logical DB
        // content. Its size is zero; physical DB size is charged separately.
        Ok((
            digest(&self.source_files)?.into(),
            digest(&self.index_files)?.into(),
        ))
    }
    fn check(&self) -> Result<()> {
        self.check_with(&|| Ok(()))
    }
    fn check_with(&self, check: &dyn Fn() -> Result<()>) -> Result<()> {
        if let Some(selection) = &self.selection {
            ensure!(
                NativeSelection::capture(&selection.library, check)? == *selection
                    && selection.index == self.index,
                ListingError::StaleGeneration
            );
        }
        let captured = Self::capture_checked(
            &self.source,
            &self.index,
            &self.recipe,
            self.selection.clone(),
            self.index_binding,
            check,
        )?;
        ensure!(captured == *self, ListingError::StaleGeneration);
        Ok(())
    }
}

/// Required on acceptance and every reviewed write/upload/export call.
/// The commitment covers the immutable review, payload and private binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurrentReview {
    pub pack_id: Uuid,
    pub generation: Uuid,
    pub review_hash: Sha256,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum GenerationBinding {
    Vector(ReviewBinding),
    Estate(EstateBinding),
}

impl GenerationBinding {
    fn vector(&self) -> Result<&ReviewBinding> {
        match self {
            Self::Vector(binding) => Ok(binding),
            Self::Estate(_) => Err(ListingError::ReviewRequired.into()),
        }
    }

    fn check(&self, store: &ReviewStore, check: &dyn Fn() -> Result<()>) -> Result<()> {
        match self {
            Self::Vector(binding) => binding.check_with(check),
            Self::Estate(binding) => store.check_estate_binding(binding, check),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EstateBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<crate::estate_authority::EstateAuthorityReview>,
    pub inventory_generation: Uuid,
    pub scan_run: Uuid,
    pub scanner_resource: PathBuf,
    pub items: Vec<EstateItemBinding>,
    pub destination_scope: Option<String>,
}

#[derive(Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct EstateItemBinding {
    pub revision: ScanRevision,
    pub item_review_sha256: Sha256,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Generation {
    current: CurrentReview,
    binding: GenerationBinding,
    review: ListingReview,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sanitizer: Option<String>,
}

/// Durable job evidence is outside the payload. An intent without a completed
/// receipt is uncertain after restart and must be reconciled, never retried as
/// a new promotion or cleaned by deleting completed destination data.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferIntent {
    pub job_id: Uuid,
    pub current: CurrentReview,
    pub destination_commitment: Sha256,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
}

/// A caller-selected application-private directory outside all collection and
/// index trees. Owner-only Unix modes are enforced.
pub struct ReviewStore {
    root: PathBuf,
    #[cfg(test)]
    clock: std::sync::Mutex<Option<chrono::DateTime<chrono::Utc>>>,
}

impl ReviewStore {
    pub fn open(root: &Path) -> Result<Self> {
        private_directory(root)?;
        Ok(Self {
            root: fs::canonicalize(root)?,
            #[cfg(test)]
            clock: Default::default(),
        })
    }

    pub(crate) fn open_existing(root: &Path) -> Result<Self> {
        let root = plain_directory(root).map_err(missing_review)?;
        check_private(&root)?;
        Ok(Self {
            root,
            #[cfg(test)]
            clock: Default::default(),
        })
    }

    fn estate_now(&self) -> chrono::DateTime<chrono::Utc> {
        #[cfg(test)]
        if let Some(now) = *self.clock.lock().unwrap() {
            return now;
        }
        chrono::Utc::now()
    }

    /// Acquire a policy lease BEFORE the cross-process per-pack mutex. Policy
    /// refresh never takes this mutex. Holding this guard serializes rebuilding,
    /// accepting and transfer promotion for the same pack UUID.
    pub fn lock<'a>(&'a self, policy: &'a ListingPolicy, pack_id: Uuid) -> Result<PackReview<'a>> {
        self.lock_pack(policy, pack_id, true, None)
    }

    fn lock_pack<'a>(
        &'a self,
        policy: &'a ListingPolicy,
        pack_id: Uuid,
        create: bool,
        cancel: Option<&'a CancellationToken>,
    ) -> Result<PackReview<'a>> {
        let lease = policy.policy_lease()?;
        check_cancel(cancel)?;
        let path = self.root.join(pack_id.to_string());
        let lock_path = path.join("pack.lock");
        let lock = if create {
            private_directory(&path)?;
            match private_file(&lock_path) {
                Ok(file) => file,
                Err(error) if lock_path.try_exists()? => {
                    open_pack_lock(&lock_path).context(error)?
                }
                Err(error) => return Err(error),
            }
        } else {
            plain_directory(&path).map_err(missing_review)?;
            check_private(&path)?;
            open_pack_lock(&lock_path).map_err(missing_review)?
        };
        loop {
            check_cancel(cancel)?;
            lease.check(policy)?;
            match fs2::FileExt::try_lock_exclusive(&lock) {
                Ok(()) => break,
                Err(error)
                    if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
                {
                    // Observe request and policy cancellation while another
                    // process owns the pack's file lock.
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => return Err(error.into()),
            }
        }
        check_cancel(cancel)?;
        lease.check(policy)?;
        Ok(PackReview {
            store: self,
            path,
            pack_id,
            policy,
            lease,
            cancel,
            _lock: lock,
        })
    }

    /// Native commands acquire policy → pack → library selection → index.
    /// Re-index never acquires a pack mutex, so policy updates and indexing
    /// cannot take these locks in reverse order.
    pub fn lock_native<'a>(
        &'a self,
        policy: &'a ListingPolicy,
        pack_id: Uuid,
        library: &Path,
    ) -> Result<NativePackReview<'a>> {
        let pack = self.lock(policy, pack_id)?;
        let index = NativeIndexFence::acquire(library)?;
        Ok(NativePackReview { pack, index })
    }

    /// Existing-generation entries validate and durably invalidate before
    /// attempting the live fence. A damaged pointer must not revive an old
    /// acceptance merely because it is restored before the next command.
    pub fn lock_native_current<'a>(
        &'a self,
        policy: &'a ListingPolicy,
        current: &CurrentReview,
        library: &Path,
    ) -> Result<NativePackReview<'a>> {
        Self::fence_current(self.lock(policy, current.pack_id)?, current, library)
    }

    pub(crate) fn lock_existing_native_current<'a>(
        &'a self,
        policy: &'a ListingPolicy,
        current: &CurrentReview,
        library: &Path,
        cancel: Option<&'a CancellationToken>,
    ) -> Result<NativePackReview<'a>> {
        let pack = self.lock_pack(policy, current.pack_id, false, cancel)?;
        Self::fence_current(pack, current, library)
    }

    fn fence_current<'a>(
        pack: PackReview<'a>,
        current: &CurrentReview,
        library: &Path,
    ) -> Result<NativePackReview<'a>> {
        let generation: Generation =
            read_json(&pack.generation_path(current).join("generation.json"))
                .map_err(|_| ListingError::StaleGeneration)?;
        let check = || pack.check_cancel();
        let selection = NativeSelection::capture(library, &check);
        check()?;
        if selection.as_ref().ok() != generation.binding.vector()?.selection.as_ref() {
            pack.invalidate(current, "native index selection changed or binding absent")?;
            return Err(ListingError::StaleGeneration.into());
        }
        let index = match NativeIndexFence::acquire_mode(library, true, &check) {
            Ok(index) => index,
            Err(error) => {
                if error.chain().any(|e| {
                    e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                }) {
                    pack.invalidate(current, "native index lock missing or invalid")?;
                    return Err(ListingError::StaleGeneration.into());
                }
                return Err(error);
            }
        };
        let native = NativePackReview { pack, index };
        native.inspect(current)?;
        Ok(native)
    }
}

fn missing_review(error: anyhow::Error) -> anyhow::Error {
    if error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        ListingError::StaleGeneration.into()
    } else {
        error
    }
}

fn open_pack_lock(path: &Path) -> Result<File> {
    check_regular(path)?;
    check_private(path)?;
    Ok(OpenOptions::new().write(true).open(path)?)
}

pub(crate) fn check_cancel(cancel: Option<&CancellationToken>) -> Result<()> {
    ensure!(
        !cancel.is_some_and(CancellationToken::is_cancelled),
        "listing handoff cancelled"
    );
    Ok(())
}

pub struct NativePackReview<'a> {
    // Drop the inner index fences before releasing the outer pack mutex.
    index: NativeIndexFence,
    pack: PackReview<'a>,
}

impl NativePackReview<'_> {
    /// Local UI mapping only; never serialized into a review or payload.
    pub fn source_mapping(&self, current: &CurrentReview) -> Result<BTreeMap<String, String>> {
        self.inspect(current)?;
        let (_, private) = self.edit_origin(current)?;
        Ok(serde_json::from_value(private["mapping"].clone())?)
    }

    pub(crate) fn edit_origin(
        &self,
        current: &CurrentReview,
    ) -> Result<(ListingReview, serde_json::Value)> {
        // Mutation invalidation revokes delivery authority, while the latest
        // immutable generation remains usable solely as an edit precondition.
        let generation = self.pack.validate_inner(current, false, true)?;
        ensure!(
            generation.binding.vector()?.selection.as_ref() == Some(&self.index.selection),
            ListingError::StaleGeneration
        );
        if let Some(source) = vz_core::storage::State::review_selected_folder(self.index_path())? {
            if source != generation.binding.vector()?.source {
                self.pack
                    .invalidate(current, "selected source folder changed")?;
                return Err(ListingError::StaleGeneration.into());
            }
        }
        let private: serde_json::Value =
            read_json(&self.pack.generation_path(current).join("private.json"))?;
        if generation
            .review
            .metadata_inventory
            .iter()
            .any(|e| e.kind == "Office part")
        {
            ensure!(
                private["office_allowlist_version"].as_u64()
                    == Some(vz_core::office::ALLOWLIST_VERSION.into()),
                ListingError::ReviewRequired
            );
        }
        ensure!(
            generation.sanitizer.as_deref()
                == Some(
                    format!("native-sanitizer-v2:{}", String::from(digest(&private)?)).as_str()
                ),
            ListingError::ReviewRequired
        );
        Ok((generation.review, private))
    }
    #[cfg(feature = "listing-originals")]
    pub(crate) fn origin_original(&self, current: &CurrentReview, name: &str) -> Result<Vec<u8>> {
        self.edit_origin(current)?;
        let path = self
            .pack
            .generation_path(current)
            .join("payload/originals-0001.zip");
        let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
        let mut part = zip.by_name(name)?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut part, &mut bytes)?;
        Ok(bytes)
    }
    pub(crate) fn cancellation_token(&self) -> tokio_util::sync::CancellationToken {
        self.pack.lease.cancellation_token()
    }
    pub(crate) fn begin_rebuild(&self) -> Result<()> {
        self.check_policy()?;
        if let Some((_, current)) = self.pack.head()? {
            self.pack.invalidate(&current, "seller requested rebuild")?;
        }
        Ok(())
    }
    /// Only sanitizer-certified, accepted generations expose bytes to adapters.
    pub(crate) fn reviewed_payload(
        &self,
        current: &CurrentReview,
    ) -> Result<(PathBuf, Vec<String>)> {
        self.certified_payload(current, true)
    }

    pub(crate) fn check_sanitizer(&self, current: &CurrentReview) -> Result<()> {
        self.certified_payload(current, false)?;
        Ok(())
    }

    fn certified_payload(
        &self,
        current: &CurrentReview,
        accepted: bool,
    ) -> Result<(PathBuf, Vec<String>)> {
        self.check_native(current, accepted)?;
        let generation = self.pack.validate(current, accepted)?;
        ensure!(
            generation.review.metadata_inventory_schema_version == 1
                && !generation.review.metadata_inventory.is_empty(),
            ListingError::ReviewRequired
        );
        let path = self.pack.generation_path(current);
        let private: serde_json::Value = read_json(&path.join("private.json"))?;
        if generation
            .review
            .metadata_inventory
            .iter()
            .any(|e| e.kind == "Office part")
        {
            ensure!(
                private["office_allowlist_version"].as_u64()
                    == Some(vz_core::office::ALLOWLIST_VERSION.into()),
                ListingError::ReviewRequired
            );
        }
        // v1 permitted path-derived IDs. Even accepted v1 generations require
        // rebuilding; a software upgrade must not keep delivering those IDs.
        let certificate = format!("native-sanitizer-v2:{}", String::from(digest(&private)?));
        ensure!(
            generation.sanitizer.as_deref() == Some(&certificate),
            ListingError::ReviewRequired
        );
        #[cfg(not(feature = "listing-originals"))]
        crate::vector_payload::verify_checked(&path.join("payload"), &|| self.pack.check_cancel())?;
        let terms = serde_json::from_value(private["identity_terms"].clone())?;
        Ok((path.join("payload"), terms))
    }

    pub(crate) fn intent(
        &self,
        current: &CurrentReview,
        destination: &str,
    ) -> Result<TransferIntent> {
        self.check_accepted(current)?;
        self.pack.record_transfer_intent_at(
            current,
            digest(&destination)?,
            Some(destination.into()),
        )
    }

    pub(crate) fn completed(
        &self,
        intent: &TransferIntent,
        evidence: &impl Serialize,
    ) -> Result<()> {
        self.check_accepted(&intent.current)?;
        // Acceptance harness only: fail after destination promotion but before
        // the durable receipt. Release builds cannot enable this fault.
        #[cfg(all(debug_assertions, feature = "listing-preview-harness"))]
        ensure!(
            !transfer_fault_enabled(
                cfg!(feature = "listing-preview-harness"),
                cfg!(debug_assertions),
                std::env::var_os("VZ_TEST_LOST_TRANSFER_RECEIPT").as_deref(),
            ),
            "injected lost transfer receipt"
        );
        self.pack
            .record_completed_transfer(intent, digest(&(intent, evidence))?)?;
        Ok(())
    }

    /// Only call after verifying every remote byte for this exact destination.
    /// Keep the original job binding when recovering a lost completion receipt.
    pub(crate) fn resolve_verified_transfers(
        &self,
        current: &CurrentReview,
        destination: &str,
        evidence: &impl Serialize,
    ) -> Result<()> {
        self.check_accepted(current)?;
        let commitment = digest(&destination)?;
        for intent in self.pack.uncertain_transfers(current)? {
            if intent.destination.as_deref() == Some(destination)
                && intent.destination_commitment == commitment
            {
                self.completed(&intent, evidence)?;
            }
        }
        Ok(())
    }
    pub(crate) fn index_path(&self) -> &Path {
        &self.index.selection.index
    }
    pub(crate) fn check_policy(&self) -> Result<()> {
        Ok(self.pack.lease.check(self.pack.policy)?)
    }
    /// The per-pack random key never enters a delivered generation. Holding the
    /// pack mutex serializes creation; private_file enforces owner-only storage.
    pub(crate) fn identity_key(&self) -> Result<[u8; 32]> {
        self.check_policy()?;
        let path = self.pack.path.join("identity-key.json");
        if !path.try_exists()? {
            let mut key = [0; 32];
            key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
            key[16..].copy_from_slice(Uuid::new_v4().as_bytes());
            write_json(&path, &key)?;
        }
        read_json(&path)
    }

    pub(crate) fn work(&self) -> Result<PathBuf> {
        self.check_policy()?;
        let path = self
            .pack
            .path
            .join(format!("build-{}.partial", Uuid::new_v4()));
        private_directory(&path)?;
        Ok(path)
    }
    pub(crate) fn freeze_sanitized(
        &self,
        binding: ReviewBinding,
        review: ListingReview,
        payload: &Path,
        private: serde_json::Value,
    ) -> Result<CurrentReview> {
        self.pack.freeze_inner(
            GenerationBinding::Vector(binding),
            review,
            payload,
            Some(private),
            &|| Ok(()),
        )
    }
    /// Only a sanitizer rebuild may call freeze with this captured binding.
    pub fn capture(&self, source: &Path) -> Result<ReviewBinding> {
        self.pack.lease.check(self.pack.policy)?;
        self.index.check_source(source)?;
        let index = &self.index.selection.index;
        let binding = ReviewBinding::capture_version(
            source,
            index,
            &index.join("recipe.json"),
            Some(self.index.selection.clone()),
            Some(2),
        )?;
        binding.check()?;
        self.pack.lease.check(self.pack.policy)?;
        Ok(binding)
    }

    fn check_native(&self, current: &CurrentReview, accepted: bool) -> Result<ListingReview> {
        let generation = self.pack.validate(current, accepted)?;
        if generation.binding.vector()?.selection.as_ref() != Some(&self.index.selection) {
            self.pack
                .invalidate(current, "native index selection changed or binding absent")?;
            return Err(ListingError::StaleGeneration.into());
        }
        if accepted
            || self
                .pack
                .generation_path(current)
                .join("accepted.json")
                .try_exists()?
        {
            self.pack.accepted_review(generation)
        } else {
            Ok(generation.review)
        }
    }

    pub fn inspect(&self, current: &CurrentReview) -> Result<ListingReview> {
        self.check_native(current, false)
    }
    pub fn accept(&self, current: &CurrentReview) -> Result<ListingReview> {
        self.check_native(current, false)?;
        self.pack.accept(current)
    }
    pub fn check_accepted(&self, current: &CurrentReview) -> Result<ListingReview> {
        self.check_native(current, true)
    }
}

pub struct PackReview<'a> {
    store: &'a ReviewStore,
    path: PathBuf,
    pack_id: Uuid,
    policy: &'a ListingPolicy,
    lease: PolicyLease,
    cancel: Option<&'a CancellationToken>,
    _lock: File,
}

impl Drop for PackReview<'_> {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self._lock);
    }
}

impl PackReview<'_> {
    fn check_cancel(&self) -> Result<()> {
        check_cancel(self.cancel)
    }

    pub(crate) fn check_policy(&self) -> Result<()> {
        self.check_cancel()?;
        Ok(self.lease.check(self.policy)?)
    }

    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.lease.cancellation_token()
    }

    fn invalidate(&self, current: &CurrentReview, reason: &str) -> Result<()> {
        self.check_cancel()?;
        let path = self.generation_path(current).join("invalidated.json");
        if !path.try_exists()? {
            write_json(&path, &reason)?;
        }
        Ok(())
    }
    /// Persist an uncertified storage payload. No source
    /// mappings or terms are copied from private state into this payload.
    /// This method does not certify metadata safety or enable delivery.
    pub fn freeze(
        &self,
        binding: ReviewBinding,
        review: ListingReview,
        payload: &Path,
    ) -> Result<CurrentReview> {
        self.freeze_inner(
            GenerationBinding::Vector(binding),
            review,
            payload,
            None,
            &|| Ok(()),
        )
    }

    fn freeze_inner(
        &self,
        binding: GenerationBinding,
        mut review: ListingReview,
        payload: &Path,
        private: Option<serde_json::Value>,
        progress: &dyn Fn() -> Result<()>,
    ) -> Result<CurrentReview> {
        let check = || {
            progress()?;
            self.check_policy()
        };
        check()?;
        if let GenerationBinding::Vector(vector) = &binding {
            ensure!(review.estate.is_none(), ListingError::ReviewRequired);
            for protected in [&vector.source, &vector.index] {
                ensure!(
                    !self.store.root.starts_with(protected)
                        && !protected.starts_with(&self.store.root),
                    "review store must be outside source and index trees"
                );
            }
        } else {
            ensure!(
                review.estate.is_some() && private.is_some(),
                ListingError::ReviewRequired
            );
        }
        ensure!(
            review.pack_id == self.pack_id && review.pack_id.get_version_num() == 4,
            "new reviews require the pack's UUID v4"
        );
        ensure!(
            review.accepted_review_hash.is_none()
                && review.completed_transfer_fingerprint.is_none(),
            "new generation cannot inherit acceptance or transfer"
        );
        binding.check(self.store, &check)?;
        let generation = Uuid::new_v4();
        let partial = self.path.join(format!("{generation}.partial"));
        private_directory(&partial)?;
        let result = (|| {
            let staged = partial.join("payload");
            private_directory(&staged)?;
            let files = tree_checked(payload, progress)?;
            ensure!(!files.is_empty(), "empty reviewed payload");
            for (name, expected) in &files {
                self.lease.check(self.policy)?;
                let target = staged.join(name);
                private_parents(&staged, Path::new(name))?;
                let mut input = File::open(payload.join(name))?.take(expected.size + 1);
                let mut output = private_file(&target)?;
                let cancel = self.lease.cancellation_token();
                let mut copied = 0;
                let mut buffer = [0; 65536];
                loop {
                    progress()?;
                    ensure!(!cancel.is_cancelled(), ListingError::StaleGeneration);
                    let count = input.read(&mut buffer)?;
                    if count == 0 {
                        break;
                    }
                    output.write_all(&buffer[..count])?;
                    copied += count as u64;
                }
                ensure!(copied == expected.size, "payload changed while staging");
                output.sync_all()?;
                ensure!(
                    hash_file_checked(&target, progress)? == *expected,
                    "payload changed while staging"
                );
            }
            ensure!(
                tree_checked(payload, progress)? == files
                    && tree_checked(&staged, progress)? == files,
                "payload changed while staging"
            );
            review.staged_artifacts = files
                .into_iter()
                .map(|(artifact, hash)| StagedArtifact {
                    artifact,
                    size: hash.size,
                    sha256: hash.sha256,
                })
                .collect();
            if let GenerationBinding::Vector(vector) = &binding {
                (review.source_revision, review.index_revision) = vector.revisions()?;
                review.embedding_recipe_sha256 = vector.recipe_sha256.clone();
            } else if let Some(profile) = &review.estate {
                profile.check_artifacts(&review.staged_artifacts)?;
            }
            let sanitizer = private
                .as_ref()
                .map(digest)
                .transpose()?
                .map(|hash| format!("native-sanitizer-v2:{}", String::from(hash)));
            if let Some(private) = &private {
                write_json(&partial.join("private.json"), private)?;
            }
            let review_hash = generation_hash(&binding, &review, &sanitizer)?;
            let current = CurrentReview {
                pack_id: self.pack_id,
                generation,
                review_hash,
            };
            let record = Generation {
                current: current.clone(),
                binding,
                review,
                sanitizer,
            };
            write_json(&partial.join("generation.json"), &record)?;
            record.binding.check(self.store, &check)?;
            self.lease.check(self.policy)?;
            // Persist nested directory entries as well as file data before
            // exposing the immutable generation after a power loss.
            for entry in walkdir::WalkDir::new(&partial).contents_first(true) {
                let entry = entry?;
                if entry.file_type().is_dir() {
                    sync_directory(entry.path())?;
                }
            }
            check()?;
            fs::rename(&partial, self.path.join(generation.to_string()))?;
            sync_directory(&self.path)?;
            // Append a monotonically ordered head instead of overwriting a
            // pointer.
            let sequence = self.head()?.map_or(Ok(0), |(n, _)| {
                n.checked_add(1).context("generation overflow")
            })?;
            write_json(
                &self.path.join(format!("head-{sequence:020}.json")),
                &current,
            )?;
            Ok(current)
        })();
        if result.is_err() {
            // Only this call's UUID-owned incomplete stage is removable.
            let _ = fs::remove_dir_all(&partial);
        }
        result
    }

    pub fn accept(&self, current: &CurrentReview) -> Result<ListingReview> {
        let generation = self.validate(current, false)?;
        let receipt = self.generation_path(current).join("accepted.json");
        if let GenerationBinding::Estate(binding) = &generation.binding {
            self.write_estate_acceptance(current, binding, &receipt)?;
        } else if !receipt.try_exists()? {
            write_json(&receipt, &current.review_hash)?;
        }
        if let Err(error) = self.lease.check(self.policy) {
            // Keep the append-only acceptance evidence, but never let a policy
            // cancellation during its durable write revive it on restart.
            self.invalidate(current, "policy changed during acceptance")?;
            return Err(error.into());
        }
        self.accepted_review(generation)
    }

    /// Validate before EACH destination write and final promotion while holding
    /// this guard. Only the native certified boundary additionally exposes a
    /// payload after checking the preview/sanitizer gate.
    pub fn check_accepted(&self, current: &CurrentReview) -> Result<ListingReview> {
        let generation = self.validate(current, true)?;
        self.accepted_review(generation)
    }

    pub fn record_transfer_intent(
        &self,
        current: &CurrentReview,
        destination_commitment: Sha256,
    ) -> Result<TransferIntent> {
        self.record_transfer_intent_at(current, destination_commitment, None)
    }

    fn record_transfer_intent_at(
        &self,
        current: &CurrentReview,
        destination_commitment: Sha256,
        destination: Option<String>,
    ) -> Result<TransferIntent> {
        self.check_accepted(current)?;
        let intent = TransferIntent {
            job_id: Uuid::new_v4(),
            current: current.clone(),
            destination_commitment,
            destination,
        };
        write_json(
            &self
                .generation_path(current)
                .join(format!("transfer-{}.json", intent.job_id)),
            &intent,
        )?;
        Ok(intent)
    }

    /// Call only after destination readback and successful promotion. Storage
    /// records evidence, not proof of provider success; C1 transfer adapters must
    /// compute the fingerprint from the actual destination inventory.
    pub fn record_completed_transfer(
        &self,
        intent: &TransferIntent,
        fingerprint: Sha256,
    ) -> Result<ListingReview> {
        let mut review = self.check_accepted(&intent.current)?;
        let path = self.generation_path(&intent.current);
        let stored: TransferIntent =
            read_json(&path.join(format!("transfer-{}.json", intent.job_id)))?;
        ensure!(
            stored.job_id == intent.job_id
                && stored.destination == intent.destination
                && stored.current == intent.current
                && stored.destination_commitment == intent.destination_commitment,
            ListingError::StaleGeneration
        );
        let receipt = path.join(format!("completed-{}.json", intent.job_id));
        if receipt.try_exists()? {
            ensure!(
                read_json::<Sha256>(&receipt)? == fingerprint,
                "transfer receipt conflict"
            );
        } else {
            write_json(&receipt, &fingerprint)?;
        }
        review.completed_transfer_fingerprint = Some(fingerprint);
        Ok(review)
    }

    /// Recover the exact completed transfer binding after restart. Do not use
    /// an arbitrary latest destination when building a later handoff.
    pub fn completed_transfer(&self, intent: &TransferIntent) -> Result<ListingReview> {
        let mut review = self.check_accepted(&intent.current)?;
        let path = self.generation_path(&intent.current);
        let stored: TransferIntent =
            read_json(&path.join(format!("transfer-{}.json", intent.job_id)))?;
        ensure!(
            stored.job_id == intent.job_id
                && stored.destination == intent.destination
                && stored.current == intent.current
                && stored.destination_commitment == intent.destination_commitment,
            ListingError::StaleGeneration
        );
        review.completed_transfer_fingerprint = Some(read_json(
            &path.join(format!("completed-{}.json", intent.job_id)),
        )?);
        Ok(review)
    }

    pub fn uncertain_transfers(&self, current: &CurrentReview) -> Result<Vec<TransferIntent>> {
        ensure!(
            current.pack_id == self.pack_id,
            ListingError::StaleGeneration
        );
        let path = self.generation_path(current);
        let mut intents = Vec::new();
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("transfer-"))
                .and_then(|n| n.strip_suffix(".json"))
            {
                let id = Uuid::parse_str(id)?;
                if !path.join(format!("completed-{id}.json")).try_exists()? {
                    let intent: TransferIntent = read_json(&entry.path())?;
                    ensure!(
                        intent.job_id == id && intent.current == *current,
                        "transfer intent binding mismatch"
                    );
                    intents.push(intent);
                }
            }
        }
        Ok(intents)
    }

    fn accepted_review(&self, generation: Generation) -> Result<ListingReview> {
        let mut review = generation.review;
        let accepted: Sha256 = read_json(
            &self
                .generation_path(&generation.current)
                .join("accepted.json"),
        )
        .map_err(|_| ListingError::StaleGeneration)?;
        ensure!(
            accepted == generation.current.review_hash,
            ListingError::StaleGeneration
        );
        review.accepted_review_hash = Some(accepted);
        Ok(review)
    }

    fn generation_path(&self, current: &CurrentReview) -> PathBuf {
        self.path.join(current.generation.to_string())
    }

    fn validate(&self, current: &CurrentReview, require_accepted: bool) -> Result<Generation> {
        self.validate_inner(current, require_accepted, false)
    }
    fn validate_inner(
        &self,
        current: &CurrentReview,
        require_accepted: bool,
        edit_origin: bool,
    ) -> Result<Generation> {
        let check = || self.check_cancel();
        check()?;
        self.lease.check(self.policy)?;
        ensure!(
            current.pack_id == self.pack_id
                && self
                    .head()
                    .map_err(|_| ListingError::StaleGeneration)?
                    .map(|(_, h)| h)
                    == Some(current.clone()),
            ListingError::StaleGeneration
        );
        let path = self.generation_path(current);
        check_private_tree(&path, &check)?;
        if edit_origin {
            ensure!(
                !path.join("edit-origin-revoked.json").try_exists()?,
                ListingError::StaleGeneration
            );
            if path.join("invalidated.json").try_exists()? {
                let reason: String = read_json(&path.join("invalidated.json"))?;
                ensure!(
                    reason == "seller requested rebuild",
                    ListingError::StaleGeneration
                );
            }
        }
        ensure!(
            edit_origin || !path.join("invalidated.json").try_exists()?,
            ListingError::StaleGeneration
        );
        let generation: Generation =
            read_json(&path.join("generation.json")).map_err(|_| ListingError::StaleGeneration)?;
        check()?;
        ensure!(
            generation.current == *current
                && generation_hash(
                    &generation.binding,
                    &generation.review,
                    &generation.sanitizer
                )? == current.review_hash,
            ListingError::StaleGeneration
        );
        let expected = generation
            .review
            .staged_artifacts
            .iter()
            .map(|f| {
                (
                    f.artifact.clone(),
                    FileHash {
                        size: f.size,
                        sha256: f.sha256.clone(),
                    },
                )
            })
            .collect();
        if matches!(&generation.binding, GenerationBinding::Estate(_)) {
            crate::listing_commands::require_estate(self.policy)?;
        }
        let binding = generation.binding.check(self.store, &check);
        check()?;
        let binding_changed = match binding {
            Ok(()) => false,
            Err(error)
                if error
                    .downcast_ref::<vz_core::storage::ReviewDatabaseBusy>()
                    .is_some() =>
            {
                return Err(error)
            }
            Err(_) => true,
        };
        if binding_changed
            || tree_checked(&path.join("payload"), &check).ok().as_ref() != Some(&expected)
        {
            check()?;
            if edit_origin && !path.join("edit-origin-revoked.json").try_exists()? {
                write_json(
                    &path.join("edit-origin-revoked.json"),
                    &"source/index/recipe/staged bytes changed",
                )?;
            }
            // Durable invalidation: reverting changed source/staged bytes must
            // never revive previously accepted work after restart.
            self.invalidate(
                current,
                "source/index/recipe/staged bytes changed or unreadable",
            )?;
            return Err(ListingError::StaleGeneration.into());
        }
        if require_accepted {
            ensure!(
                path.join("accepted.json").try_exists()?,
                ListingError::ReviewRequired
            );
        }
        // Hashing can be long-running. A policy change during verification must
        // cancel the operation before it returns authority to its caller.
        self.lease.check(self.policy)?;
        Ok(generation)
    }

    fn head(&self) -> Result<Option<(u64, CurrentReview)>> {
        let mut latest = None;
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(n) = name
                .strip_prefix("head-")
                .and_then(|s| s.strip_suffix(".json"))
            {
                let sequence: u64 = n.parse().context("invalid review head")?;
                if latest.as_ref().is_none_or(|(old, _)| sequence > *old) {
                    latest = Some((sequence, read_json(&entry.path())?));
                }
            }
        }
        Ok(latest)
    }
}

pub(crate) fn digest(value: &impl Serialize) -> Result<Sha256> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    format!("{:x}", Hasher::digest(serde_json::to_vec(&value)?))
        .try_into()
        .map_err(anyhow::Error::msg)
}

fn generation_hash(
    binding: &GenerationBinding,
    review: &ListingReview,
    sanitizer: &Option<String>,
) -> Result<Sha256> {
    if sanitizer.is_some() {
        digest(&(binding, review, sanitizer))
    } else {
        digest(&(binding, review))
    }
}

fn check_regular(path: &Path) -> Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_file(), "review input must be a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.nlink() == 1,
            "hard-linked review input is forbidden"
        );
    }
    Ok(metadata)
}

fn hash_file_checked(path: &Path, check: &dyn Fn() -> Result<()>) -> Result<FileHash> {
    check()?;
    let metadata = check_regular(path)?;
    ensure!(metadata.len() <= MAX_BYTES, "review file byte limit");
    // An empty writer.lock still participates in the tree commitment. Taking
    // zero bytes preserves its empty-file hash without reading the lock file.
    let limit = if metadata.len() == 0 {
        0
    } else {
        MAX_BYTES + 1
    };
    let (size, sha256) = crate::hash_reader(File::open(path)?.take(limit), check)?;
    ensure!(
        size == metadata.len() && size <= MAX_BYTES && check_regular(path)?.len() == size,
        "review input changed while hashing"
    );
    Ok(FileHash {
        size,
        sha256: sha256.try_into().map_err(anyhow::Error::msg)?,
    })
}

fn plain_directory(path: &Path) -> Result<PathBuf> {
    // Reject links in all ancestors as well as the leaf.
    for ancestor in path.ancestors() {
        if !ancestor.as_os_str().is_empty() {
            ensure!(
                !fs::symlink_metadata(ancestor)?.file_type().is_symlink(),
                "linked review directory"
            );
        }
    }
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "review directory required"
    );
    Ok(fs::canonicalize(path)?)
}

/// Only the index root has reserved names. Source and payload walkers retain
/// the original strict tree rule, including directories named `.vz-scan`.
fn index_tree(
    root: &Path,
    flat: bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<BTreeMap<String, FileHash>> {
    check()?;
    plain_directory(root)?;
    let mut bytes = 0_u64;
    for name in ["state.sqlite", "state.sqlite-wal", "state.sqlite-shm"] {
        let path = root.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                let metadata = check_regular(&path)?;
                if name == "state.sqlite" {
                    bytes = metadata.len();
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    ensure!(bytes <= MAX_BYTES, "review tree byte limit");
    let (content, referenced) = if root.join("state.sqlite").exists() {
        let (digest, generations) = vz_core::storage::State::review_content_checked(root, check)?;
        (
            Some(digest.try_into().map_err(anyhow::Error::msg)?),
            generations,
        )
    } else {
        (None, Default::default())
    };
    let mut files = BTreeMap::new();
    if let Some(sha256) = content {
        files.insert("state.sqlite".into(), FileHash { size: 0, sha256 });
    }
    strict_tree(root, bytes, files, check, |entry| {
        let Ok(relative) = entry.path().strip_prefix(root) else {
            return true;
        };
        if ["state.sqlite", "state.sqlite-wal", "state.sqlite-shm"]
            .iter()
            .any(|name| relative == Path::new(name))
        {
            return false;
        }
        if relative == Path::new(".vz-scan")
            || relative == Path::new(".vz-validation")
            || (flat
                && (relative == Path::new("indexes") || relative == Path::new("active-index.json")))
        {
            return false;
        }
        if relative.parent() == Some(Path::new("generations")) {
            return referenced.contains(&entry.file_name().to_string_lossy().into_owned());
        }
        true
    })
}

#[cfg(test)]
fn tree(root: &Path) -> Result<BTreeMap<String, FileHash>> {
    tree_checked(root, &|| Ok(()))
}

fn tree_checked(root: &Path, check: &dyn Fn() -> Result<()>) -> Result<BTreeMap<String, FileHash>> {
    strict_tree(root, 0, BTreeMap::new(), check, |_| true)
}

fn strict_tree(
    root: &Path,
    mut bytes: u64,
    mut files: BTreeMap<String, FileHash>,
    check: &dyn Fn() -> Result<()>,
    include: impl FnMut(&walkdir::DirEntry) -> bool,
) -> Result<BTreeMap<String, FileHash>> {
    plain_directory(root)?;
    // Logical SQLite rows do not consume the physical file-entry budget.
    let logical_entries = files.len();
    for (count, entry) in walkdir::WalkDir::new(root)
        .max_depth(64)
        .into_iter()
        .filter_entry(include)
        .enumerate()
    {
        check()?;
        ensure!(count <= MAX_FILES, "review tree entry count limit");
        let entry = entry?;
        if entry.file_type().is_dir() {
            ensure!(entry.depth() < 64, "review directory depth limit");
            plain_directory(entry.path())?;
            continue;
        }
        ensure!(
            files.len() - logical_entries < MAX_FILES,
            "review file count limit"
        );
        let hash = hash_file_checked(entry.path(), check)?;
        bytes = bytes
            .checked_add(hash.size)
            .context("review byte overflow")?;
        ensure!(bytes <= MAX_BYTES, "review total byte limit");
        let name = entry
            .path()
            .strip_prefix(root)?
            .to_str()
            .context("review paths must be UTF-8")?
            .replace('\\', "/");
        ensure!(files.insert(name, hash).is_none(), "duplicate review path");
    }
    Ok(files)
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        {
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(path)?;
            #[cfg(target_os = "macos")]
            macos::clear(&File::open(path)?)?;
        }
    }
    plain_directory(path)?;
    check_private(path)
}

fn check_private(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            fs::metadata(path)?.permissions().mode() & 0o077 == 0,
            "review storage must be owner-only"
        );
    }
    #[cfg(target_os = "macos")]
    macos::check(&File::open(path)?)?;
    #[cfg(not(unix))]
    anyhow::bail!("private review directory ACL enforcement is not implemented on this platform");
    #[allow(unreachable_code)]
    Ok(())
}

fn check_private_tree(root: &Path, check: &dyn Fn() -> Result<()>) -> Result<()> {
    for (count, entry) in walkdir::WalkDir::new(root)
        .max_depth(64)
        .into_iter()
        .enumerate()
    {
        check()?;
        ensure!(count <= MAX_FILES, "private storage entry limit");
        let entry = entry?;
        ensure!(
            entry.file_type().is_dir() || entry.file_type().is_file(),
            "private storage must not contain links or special files"
        );
        check_private(entry.path())?;
    }
    Ok(())
}

fn private_parents(root: &Path, name: &Path) -> Result<()> {
    let mut path = root.to_path_buf();
    if let Some(parent) = name.parent() {
        for component in parent.components() {
            ensure!(
                matches!(component, std::path::Component::Normal(_)),
                "unsafe staged path"
            );
            path.push(component);
            private_directory(&path)?;
        }
    }
    Ok(())
}

pub(crate) fn private_file(path: &Path) -> Result<File> {
    {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        // Remove inherited grants while the file is still empty, before any
        // caller can write private bytes through this handle.
        #[cfg(target_os = "macos")]
        macos::clear(&file)?;
        Ok(file)
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    // Unique partial prevents readers from accepting a torn final record.
    let partial = path.with_extension(format!("{}.partial", Uuid::new_v4()));
    let result = (|| {
        let bytes = serde_json::to_vec(value)?;
        ensure!(
            bytes.len() as u64 <= MAX_RECORD_BYTES,
            "review record size limit"
        );
        let mut file = private_file(&partial)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        // Caller holds the pack mutex. Never overwrite committed evidence.
        ensure!(!path.try_exists()?, "review record already exists");
        fs::rename(&partial, path)?;
        sync_directory(path.parent().context("review parent")?)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    check_private(path)?;
    read_input_json(path)
}

fn read_input_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    ensure!(
        check_regular(path)?.len() <= MAX_RECORD_BYTES,
        "review record size limit"
    );
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_RECORD_BYTES,
        "review record size limit"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) use tests::with_accepted_transfer_fixture;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        listing_policy::{ManagedPolicy, PolicySource},
        review::ReviewVersion,
    };
    use std::sync::{Arc, Mutex};

    struct Policy(Mutex<ManagedPolicy>);
    impl PolicySource for Policy {
        fn read(&self) -> ManagedPolicy {
            *self.0.lock().unwrap()
        }
    }
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("vz-review-{}", Uuid::new_v4()));
            private_directory(&path).unwrap();
            for directory in ["source", "index", "rebuilt"] {
                private_directory(&path.join(directory)).unwrap();
            }
            fs::write(path.join("source/original.txt"), "private original").unwrap();
            fs::write(
                path.join("index/recipe.json"),
                r#"{"model":"fixture","dimensions":4}"#,
            )
            .unwrap();
            fs::write(path.join("index/generation.json"), "index-v1").unwrap();
            fs::write(path.join("rebuilt/document-0001.txt"), "reviewed text").unwrap();
            Self(path)
        }
        fn binding(&self) -> ReviewBinding {
            ReviewBinding::capture(
                &self.0.join("source"),
                &self.0.join("index"),
                &self.0.join("index/recipe.json"),
            )
            .unwrap()
        }
        fn freeze(&self, pack: &PackReview<'_>) -> CurrentReview {
            self.freeze_bound(pack, self.binding())
        }
        fn freeze_bound(&self, pack: &PackReview<'_>, binding: ReviewBinding) -> CurrentReview {
            pack.freeze(
                binding,
                ListingReview {
                    estate: None,
                    schema_version: ReviewVersion::V1,
                    pack_id: pack.pack_id,
                    staged_artifacts: vec![],
                    metadata_inventory_schema_version: 1,
                    metadata_inventory: Vec::new(),
                    projection_inventory: Vec::new(),
                    source_revision: String::new(),
                    index_revision: String::new(),
                    embedding_recipe_sha256: digest(&"placeholder").unwrap(),
                    warnings: vec!["Unknown language at document 1".into()],
                    exclusions: vec![],
                    accepted_review_hash: None,
                    completed_transfer_fingerprint: None,
                },
                &self.0.join("rebuilt"),
            )
            .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn policy() -> (Arc<Policy>, ListingPolicy) {
        let source = Arc::new(Policy(Mutex::new(ManagedPolicy::Allowed)));
        (source.clone(), ListingPolicy::new(source))
    }

    pub(crate) fn with_accepted_transfer_fixture(
        name: &str,
        bytes: &[u8],
        run: impl FnOnce(&ReviewStore, &ListingPolicy, &CurrentReview, &Path),
    ) {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("rebuilt").join(name), bytes).unwrap();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let (_, policy) = policy();
        let pack = store.lock(&policy, Uuid::new_v4()).unwrap();
        let current = fixture.freeze(&pack);
        pack.accept(&current).unwrap();
        let directory = pack.generation_path(&current);
        drop(pack);
        run(&store, &policy, &current, &directory);
    }
    fn stale<T>(result: Result<T>) {
        assert!(matches!(
            result.err().unwrap().downcast_ref::<ListingError>(),
            Some(ListingError::StaleGeneration)
        ));
    }

    #[test]
    fn t15_v2_committed_database_orphans_and_root_scoped_prunes() {
        let f = Fixture::new();
        let root = f.0.join("index");
        drop(vz_core::storage::State::open(&root).unwrap());
        let binding = f.binding();
        assert_eq!(binding.index_binding, Some(2));
        fs::create_dir_all(root.join(".vz-scan/many/entries")).unwrap();
        fs::write(root.join(".vz-scan/many/entries/staged"), "private").unwrap();
        // Exceed the real entry budget inside the reserved workspace. Pruning
        // must happen before traversal and accounting.
        for n in 0..=MAX_FILES {
            File::create(root.join(".vz-scan/many/entries").join(n.to_string())).unwrap();
        }
        fs::create_dir_all(root.join("generations/orphan")).unwrap();
        fs::write(root.join("generations/orphan/uncommitted"), "private").unwrap();
        fs::create_dir_all(root.join(".vz-validation")).unwrap();
        fs::write(root.join(".vz-validation/marker.json"), "disposable").unwrap();
        binding.check().unwrap();
        let writer = vz_core::storage::State::open(&root).unwrap();
        let tx = writer.db.unchecked_transaction().unwrap();
        tx.execute(
            "INSERT INTO index_metadata VALUES('test','uncommitted')",
            [],
        )
        .unwrap();
        binding.check().unwrap();
        tx.rollback().unwrap();
        binding.check().unwrap();
        writer
            .db
            .execute("INSERT INTO index_metadata VALUES('test','committed')", [])
            .unwrap();
        stale(binding.check());
        drop(writer);
        let current = f.binding();
        assert_ne!(
            binding.revisions().unwrap().1,
            current.revisions().unwrap().1
        );
        fs::create_dir_all(f.0.join("source/.vz-scan")).unwrap();
        fs::write(f.0.join("source/.vz-scan/terms.txt"), "bound source").unwrap();
        stale(current.check());
    }

    #[test]
    fn t15_sidecar_writer_child() {
        let Some(root) = std::env::var_os("VZ_SIDECAR_CHILD") else {
            return;
        };
        let root = Path::new(&root);
        let writer = vz_core::storage::State::open(root).unwrap();
        writer
            .db
            .execute_batch("PRAGMA cache_size=1; PRAGMA cache_spill=ON")
            .unwrap();
        let tx = writer.db.unchecked_transaction().unwrap();
        tx.execute(
            "INSERT INTO index_metadata VALUES('pending',?1)",
            ["uncommitted".repeat(100_000)],
        )
        .unwrap();
        let wal = OpenOptions::new()
            .write(true)
            .open(root.join("state.sqlite-wal"))
            .unwrap();
        wal.set_len(MAX_BYTES + 4096).unwrap();
        fs::write(std::env::var_os("VZ_SIDECAR_READY").unwrap(), "ready").unwrap();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn t15_transient_sidecars_are_node_checked_but_never_charged_or_hashed() {
        use std::process::{Command, Stdio};
        let f = Fixture::new();
        let root = f.0.join("index");
        drop(vz_core::storage::State::open(&root).unwrap());
        let binding = f.binding();
        let ready = f.0.join("sidecar-ready");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "review_store::tests::t15_sidecar_writer_child",
                "--nocapture",
            ])
            .env("VZ_SIDECAR_CHILD", &root)
            .env("VZ_SIDECAR_READY", &ready)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !ready.exists() {
            if std::time::Instant::now() > deadline || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("sidecar child did not reach uncommitted WAL write");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(fs::metadata(root.join("state.sqlite-wal")).unwrap().len() > MAX_BYTES);
        // First capture after death, without recovery or another State open.
        binding.check().unwrap();
        #[cfg(unix)]
        {
            fs::hard_link(root.join("state.sqlite"), f.0.join("linked-database")).unwrap();
            assert!(binding.check().is_err());
        }
    }

    #[test]
    fn t15_version_one_expires_on_adoption_then_survives_warm_scan_until_cancelled_success() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let f = Fixture::new();
        let index = f.0.join("real-index");
        let source = f.0.join("source");
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let assets = repo.join(".assets");
        let engines = vz_core::engine::Engines::load_embedding(
            &assets,
            &repo.join("spike/fixtures/models.json"),
            true,
        )
        .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(vz_core::active_index::index_explicit(
            &index,
            &source,
            &engines,
            &assets,
            |_| {},
        ))
        .unwrap();
        // Reproduce the pre-seal layout.
        fs::remove_dir_all(index.join(".vz-validation")).unwrap();
        let old =
            ReviewBinding::capture_version(&source, &index, &index.join("recipe.json"), None, None)
                .unwrap();
        let new = ReviewBinding::capture(&source, &index, &index.join("recipe.json")).unwrap();
        old.check().unwrap();
        let report = rt
            .block_on(vz_core::active_index::index_explicit(
                &index,
                &source,
                &engines,
                &assets,
                |_| {},
            ))
            .unwrap();
        assert_eq!(report.skipped, 1);
        assert!(!index.join(".vz-scan/scan.sqlite").exists());
        stale(old.check());
        new.check().unwrap();
        assert!(index.join(".vz-validation").is_dir());
        let sealed =
            ReviewBinding::capture_version(&source, &index, &index.join("recipe.json"), None, None)
                .unwrap();
        let warm = rt
            .block_on(vz_core::active_index::index_explicit(
                &index,
                &source,
                &engines,
                &assets,
                |_| {},
            ))
            .unwrap();
        assert_eq!(warm.skipped, 1);
        assert!(!index.join(".vz-scan/scan.sqlite").exists());
        sealed.check().unwrap();
        let b = f.0.join("other-source");
        fs::create_dir(&b).unwrap();
        fs::write(b.join("good.txt"), "Reusable cancelled success.").unwrap();
        let stopped = AtomicBool::new(false);
        assert!(rt
            .block_on(vz_core::active_index::reindex(
                &index,
                &b,
                &engines,
                &assets,
                |_| stopped.store(true, Ordering::SeqCst),
                || stopped.load(Ordering::SeqCst)
            ))
            .is_err());
        stale(sealed.check());
        new.check().unwrap();
    }

    #[test]
    fn t15_payload_named_workspace_is_copied_and_remains_bound() {
        let f = Fixture::new();
        let (_, policy) = policy();
        fs::write(
            f.0.join("rebuilt/.vz-scan"),
            "Payload content, not an index workspace.",
        )
        .unwrap();
        let store = ReviewStore::open(&f.0.join("reviews")).unwrap();
        let pack = store.lock(&policy, Uuid::new_v4()).unwrap();
        let current = f.freeze(&pack);
        let payload = pack.generation_path(&current).join("payload/.vz-scan");
        assert_eq!(
            fs::read(&payload).unwrap(),
            b"Payload content, not an index workspace."
        );
        pack.validate(&current, false).unwrap();
        fs::write(payload, "changed payload").unwrap();
        stale(pack.validate(&current, false));
    }

    #[test]
    fn v2_rejects_over_depth_ordinary_subtrees() {
        let f = Fixture::new();
        let mut deep = f.0.join("index/ordinary");
        for _ in 0..65 {
            deep.push("d");
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("hidden"), b"bound content").unwrap();
        let error = index_tree(&f.0.join("index"), false, &|| Ok(())).unwrap_err();
        assert!(format!("{error:#}").contains("depth limit"));
    }

    #[cfg(unix)]
    #[test]
    fn v2_rejects_duplicate_normalized_paths() {
        let f = Fixture::new();
        fs::create_dir(f.0.join("index/ordinary")).unwrap();
        fs::write(f.0.join("index/ordinary/name"), b"one").unwrap();
        fs::write(f.0.join("index/ordinary\\name"), b"two").unwrap();
        let error = index_tree(&f.0.join("index"), false, &|| Ok(())).unwrap_err();
        assert!(format!("{error:#}").contains("duplicate review path"));
    }

    #[test]
    fn t15_version_one_remains_strict_and_every_new_capture_is_v2() {
        let f = Fixture::new();
        let old = ReviewBinding::capture_version(
            &f.0.join("source"),
            &f.0.join("index"),
            &f.0.join("index/recipe.json"),
            None,
            None,
        )
        .unwrap();
        old.check().unwrap();
        assert!(serde_json::to_value(&old)
            .unwrap()
            .get("index_binding")
            .is_none());
        let new = f.binding();
        assert_eq!(new.index_binding, Some(2));
        fs::create_dir_all(f.0.join("index/.vz-scan")).unwrap();
        fs::write(
            f.0.join("index/.vz-scan/scan.sqlite"),
            "cancelled scan success",
        )
        .unwrap();
        stale(old.check());
        new.check().unwrap();
    }

    #[test]
    fn t15_missing_bound_selection_lock_invalidates_before_recreation_and_contention_is_busy() {
        for export_first in [false, true] {
            let f = Fixture::new();
            let index = f.0.join("index");
            fs::write(index.join("writer.lock"), b"").unwrap();
            let (_, policy) = policy();
            let store = ReviewStore::open(&f.0.join("reviews")).unwrap();
            let guard = store.lock_native(&policy, Uuid::new_v4(), &index).unwrap();
            let current = f.freeze_bound(&guard.pack, guard.capture(&f.0.join("source")).unwrap());
            drop(guard);
            {
                let _busy = vz_core::active_index::selection_fence(&index, true).unwrap();
                let error = store
                    .lock_native_current(&policy, &current, &index)
                    .err()
                    .unwrap();
                assert!(format!("{error:#}").contains("in use"));
            }
            store
                .lock_native_current(&policy, &current, &index)
                .unwrap()
                .inspect(&current)
                .unwrap();
            fs::remove_file(index.join("index-selection.lock")).unwrap();
            if export_first {
                stale(
                    store
                        .lock_native_current(&policy, &current, &index)
                        .and_then(|native| native.reviewed_payload(&current)),
                );
            } else {
                stale(
                    store
                        .lock_native_current(&policy, &current, &index)
                        .and_then(|native| native.accept(&current)),
                );
            }
            assert!(!index.join("index-selection.lock").exists());
            fs::write(index.join("index-selection.lock"), b"").unwrap();
            let result = store.lock_native_current(&policy, &current, &index);
            assert!(
                result.is_err(),
                "restoring deleted lock revived review; export-first={export_first}"
            );
        }
    }

    #[test]
    fn accepted_legacy_sanitizer_generation_requires_rebuild_before_delivery() {
        let fixture = Fixture::new();
        let index = fixture.0.join("index");
        fs::write(index.join("writer.lock"), b"").unwrap();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let native = store.lock_native(&policy, Uuid::new_v4(), &index).unwrap();
        let initial = fixture.freeze_bound(
            &native.pack,
            native.capture(&fixture.0.join("source")).unwrap(),
        );
        let mut review = native.inspect(&initial).unwrap();
        review.metadata_inventory.push(crate::sanitize::Entry {
            location: "document-0001.txt".into(),
            kind: "text".into(),
            value: Some("reviewed text".into()),
            warning: false,
        });
        let private = serde_json::json!({"identity_terms": []});
        let current = native
            .freeze_sanitized(
                native.capture(&fixture.0.join("source")).unwrap(),
                review,
                &fixture.0.join("rebuilt"),
                private.clone(),
            )
            .unwrap();
        // Reconstruct an internally consistent, accepted v1 generation as it
        // would exist on disk after upgrading. Its bindings/hashes still pass.
        let path = native.pack.generation_path(&current);
        let mut generation: Generation = read_json(&path.join("generation.json")).unwrap();
        generation.sanitizer = Some(format!(
            "native-sanitizer-v1:{}",
            String::from(digest(&private).unwrap())
        ));
        generation.current.review_hash = generation_hash(
            &generation.binding,
            &generation.review,
            &generation.sanitizer,
        )
        .unwrap();
        let legacy = generation.current.clone();
        fs::write(
            path.join("generation.json"),
            serde_json::to_vec(&generation).unwrap(),
        )
        .unwrap();
        let (sequence, _) = native.pack.head().unwrap().unwrap();
        fs::write(
            native.pack.path.join(format!("head-{sequence:020}.json")),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        native.accept(&legacy).unwrap();
        native.check_accepted(&legacy).unwrap();
        assert!(matches!(
            native
                .reviewed_payload(&legacy)
                .unwrap_err()
                .downcast_ref::<ListingError>(),
            Some(ListingError::ReviewRequired)
        ));
    }

    #[test]
    fn verified_retry_resolves_only_matching_pending_destination_after_restart() {
        let fixture = Fixture::new();
        let index = fixture.0.join("index");
        fs::write(index.join("writer.lock"), b"").unwrap();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let destination = "http://localhost/bucket/vz/pack";
        let current;
        let pending;
        let unrelated;
        {
            let native = store.lock_native(&policy, id, &index).unwrap();
            current = fixture.freeze_bound(
                &native.pack,
                native.capture(&fixture.0.join("source")).unwrap(),
            );
            native.accept(&current).unwrap();
            pending = native.intent(&current, destination).unwrap();
            unrelated = native
                .intent(&current, "http://localhost/other/vz/pack")
                .unwrap();
            assert_eq!(native.pack.uncertain_transfers(&current).unwrap().len(), 2);
        }
        let native = store.lock_native(&policy, id, &index).unwrap();
        native
            .resolve_verified_transfers(&current, destination, &"verified inventory")
            .unwrap();
        let remaining = native.pack.uncertain_transfers(&current).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].job_id, unrelated.job_id);
        assert!(native.pack.completed_transfer(&pending).is_ok());
        // Another retry is idempotent and leaves the other destination pending.
        native
            .resolve_verified_transfers(&current, destination, &"verified inventory")
            .unwrap();
        assert_eq!(native.pack.uncertain_transfers(&current).unwrap().len(), 1);
    }

    #[test]
    fn native_review_fences_live_writer_and_selection_without_recovery() {
        let fixture = Fixture::new();
        let index = fixture.0.join("index");
        fs::write(index.join("writer.lock"), b"").unwrap();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let current;
        {
            let native = store.lock_native(&policy, id, &index).unwrap();
            let binding = native.capture(&fixture.0.join("source")).unwrap();
            current = fixture.freeze_bound(&native.pack, binding);
            native.inspect(&current).unwrap();
            native.accept(&current).unwrap();
            native.check_accepted(&current).unwrap();
            let writer = OpenOptions::new()
                .write(true)
                .open(index.join("writer.lock"))
                .unwrap();
            assert!(fs2::FileExt::try_lock_exclusive(&writer).is_err());
            assert!(vz_core::active_index::selection_fence(&index, true).is_err());
            // Neither fence opens SQLite, creates a DB nor recovers the index.
            assert!(!index.join("state.sqlite").exists());
            // An external pointer mutation is detected despite the advisory fence.
            fs::write(index.join("active-index.json"), b"{}").unwrap();
            stale(native.check_accepted(&current));
            fs::remove_file(index.join("active-index.json")).unwrap();
        }
        let native = store.lock_native(&policy, id, &index).unwrap();
        stale(native.accept(&current));
        drop(native);
        let _exclusive = vz_core::active_index::selection_fence(&index, true).unwrap();
        assert!(store.lock_native(&policy, id, &index).is_err());
    }

    #[test]
    fn native_commands_refuse_generations_without_live_native_binding() {
        let fixture = Fixture::new();
        let index = fixture.0.join("index");
        fs::write(index.join("writer.lock"), b"").unwrap();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let current;
        {
            let pack = store.lock(&policy, id).unwrap();
            current = fixture.freeze(&pack);
            pack.accept(&current).unwrap();
        }
        let native = store.lock_native(&policy, id, &index).unwrap();
        stale(native.check_accepted(&current));
        stale(native.accept(&current));
    }

    #[test]
    fn command_entry_invalidates_changed_selection_even_before_live_fence() {
        let fixture = Fixture::new();
        let index = fixture.0.join("index");
        fs::write(index.join("writer.lock"), b"").unwrap();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let current;
        {
            let native = store.lock_native(&policy, id, &index).unwrap();
            current = fixture.freeze_bound(
                &native.pack,
                native.capture(&fixture.0.join("source")).unwrap(),
            );
            native.accept(&current).unwrap();
            assert_eq!(
                native.inspect(&current).unwrap().accepted_review_hash,
                Some(current.review_hash.clone())
            );
        }
        // Resolve to another existing explicit index with byte-identical data.
        // The old index itself has not changed: only the caller's selection did.
        let other = fixture.0.join("other-index");
        private_directory(&other).unwrap();
        stale(store.lock_native_current(&policy, &current, &other));
        stale(store.lock_native_current(&policy, &current, &index));
    }

    #[test]
    fn native_fence_interoperates_with_real_storage_writer_and_recovery() {
        let fixture = Fixture::new();
        let index = fixture.0.join("index");
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let writer = vz_core::storage::State::open(&index).unwrap();
        assert!(store.lock_native(&policy, id, &index).is_err());
        drop(writer);
        let current;
        {
            let native = store.lock_native(&policy, id, &index).unwrap();
            current = fixture.freeze_bound(
                &native.pack,
                native.capture(&fixture.0.join("source")).unwrap(),
            );
            native.accept(&current).unwrap();
            let before = tree(&index).unwrap();
            assert!(vz_core::storage::State::open(&index).is_err());
            assert_eq!(tree(&index).unwrap(), before);
            native.check_accepted(&current).unwrap();
        }
        let writer = vz_core::storage::State::open(&index).unwrap();
        writer
            .db
            .execute("INSERT INTO jobs VALUES (1, 'neutral', 'ready', NULL)", [])
            .unwrap();
        drop(writer);
        stale(store.lock_native_current(&policy, &current, &index));
    }

    #[test]
    fn selected_source_guards_reject_parent_and_subfolder() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let deep = source.join("reports");
        fs::create_dir(&deep).unwrap();
        fs::rename(source.join("original.txt"), deep.join("original.txt")).unwrap();
        let index = fixture.0.join("index");
        let writer = vz_core::storage::State::open(&index).unwrap();
        writer
            .db
            .execute(
                "INSERT INTO index_metadata VALUES('selected_folder',?1)",
                [source.to_str().unwrap()],
            )
            .unwrap();
        drop(writer);
        let (_, policy) = policy();
        let store_root = tempfile::tempdir().unwrap();
        let store_root_path = fs::canonicalize(store_root.path()).unwrap();
        let store = ReviewStore::open(&store_root_path.join("reviews")).unwrap();
        for wrong in [&deep, &fixture.0] {
            let native = store.lock_native(&policy, Uuid::new_v4(), &index).unwrap();
            stale(native.capture(wrong));
            // Bind current index bytes to an incompatible source to isolate the
            // edit-origin guard from ordinary index-byte invalidation.
            let mut binding =
                ReviewBinding::capture(wrong, &index, &index.join("recipe.json")).unwrap();
            binding.selection = Some(native.index.selection.clone());
            let current = fixture.freeze_bound(&native.pack, binding);
            stale(native.edit_origin(&current));
        }
        stale(NativeIndexFence::candidate_documents(&index, &deep));
        stale(NativeIndexFence::candidate_documents(&index, &fixture.0));
        assert_eq!(
            NativeIndexFence::candidate_documents(&index, &source)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn obsolete_failure_history_does_not_block_current_review() {
        let fixture = Fixture::new();
        let index = fixture.0.join("index");
        let writer = vz_core::storage::State::open(&index).unwrap();
        writer.db.execute_batch("WITH RECURSIVE paths(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM paths WHERE n<50001) INSERT INTO jobs(path,status,reason) SELECT '/obsolete-folder/file-' || n,'failed','old failure' FROM paths;").unwrap();
        drop(writer);
        let candidates =
            NativeIndexFence::candidate_documents(&index, &fixture.0.join("source")).unwrap();
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].indexing_reason.is_none());
    }

    #[test]
    fn selected_root_metadata_write_durably_invalidates_accepted_generation() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let deep = source.join("reports");
        fs::create_dir(&deep).unwrap();
        fs::rename(source.join("original.txt"), deep.join("original.txt")).unwrap();
        let index = fixture.0.join("index");
        drop(vz_core::storage::State::open(&index).unwrap());
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let current;
        {
            let native = store.lock_native(&policy, id, &index).unwrap();
            current = fixture.freeze_bound(&native.pack, native.capture(&deep).unwrap());
            native.accept(&current).unwrap();
        }
        let writer = vz_core::storage::State::open(&index).unwrap();
        writer
            .db
            .execute(
                "INSERT INTO index_metadata VALUES('selected_folder',?1)",
                [source.to_str().unwrap()],
            )
            .unwrap();
        drop(writer);
        {
            let native = store.lock_native(&policy, id, &index).unwrap();
            stale(native.edit_origin(&current));
        }
        stale(store.lock_native_current(&policy, &current, &index));
        // Restoring old metadata cannot restore the invalidated acceptance.
        let writer = vz_core::storage::State::open(&index).unwrap();
        writer.db.execute("DELETE FROM index_metadata", []).unwrap();
        drop(writer);
        stale(store.lock_native_current(&policy, &current, &index));
    }

    #[test]
    fn policy_stop_during_acceptance_write_durably_invalidates_receipt() {
        struct StopOnRead(Mutex<Option<usize>>);
        impl PolicySource for StopOnRead {
            fn read(&self) -> ManagedPolicy {
                let mut remaining = self.0.lock().unwrap();
                match remaining.as_mut() {
                    Some(0) => ManagedPolicy::Denied,
                    Some(n) => {
                        *n -= 1;
                        ManagedPolicy::Allowed
                    }
                    None => ManagedPolicy::Allowed,
                }
            }
        }
        let fixture = Fixture::new();
        let source = Arc::new(StopOnRead(Mutex::new(None)));
        let policy = ListingPolicy::new(source.clone());
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let pack = store.lock(&policy, id).unwrap();
        let current = fixture.freeze(&pack);
        // Two validation reads succeed; the read after writing accepted.json
        // observes Off. The test exercises the persisted evidence boundary.
        *source.0.lock().unwrap() = Some(2);
        stale(pack.accept(&current));
        assert!(pack
            .generation_path(&current)
            .join("accepted.json")
            .exists());
        assert!(pack
            .generation_path(&current)
            .join("invalidated.json")
            .exists());
        drop(pack);
        *source.0.lock().unwrap() = None;
        let restarted_policy = ListingPolicy::new(source);
        let pack = store.lock(&restarted_policy, id).unwrap();
        stale(pack.check_accepted(&current));
    }

    #[test]
    fn generation_roundtrip_and_explicit_acceptance_survive_restart() {
        let fixture = Fixture::new();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let current;
        let original_record;
        {
            let pack = store.lock(&policy, id).unwrap();
            current = fixture.freeze(&pack);
            original_record =
                fs::read(pack.generation_path(&current).join("generation.json")).unwrap();
            assert_eq!(
                pack.check_accepted(&current)
                    .unwrap_err()
                    .downcast_ref::<ListingError>(),
                Some(&ListingError::ReviewRequired)
            );
            let accepted = pack.accept(&current).unwrap();
            assert_eq!(
                accepted.accepted_review_hash,
                Some(current.review_hash.clone())
            );
            assert_eq!(accepted.staged_artifacts[0].artifact, "document-0001.txt");
            assert_eq!(accepted.staged_artifacts[0].size, 13);
            assert_eq!(
                accepted.embedding_recipe_sha256,
                fixture.binding().recipe_sha256
            );
            assert!(!accepted.source_revision.is_empty());
        }
        drop(store);
        let restarted = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let pack = restarted.lock(&policy, id).unwrap();
        pack.check_accepted(&current).unwrap();
        pack.accept(&current).unwrap();
        assert_eq!(
            fs::read(pack.generation_path(&current).join("generation.json")).unwrap(),
            original_record
        );
        assert_eq!(
            fs::read_to_string(fixture.0.join("source/original.txt")).unwrap(),
            "private original"
        );
    }

    #[test]
    fn recipe_commitment_matches_native_canonical_embedding_recipe() {
        let fixture = Fixture::new();
        let pins =
            serde_json::from_str(include_str!("../../../spike/fixtures/models.json")).unwrap();
        let recipe = vz_core::engine::Recipe::from_pins(&pins, 384).unwrap();
        fs::write(
            fixture.0.join("index/recipe.json"),
            serde_json::to_vec_pretty(&recipe).unwrap(),
        )
        .unwrap();
        let expected: String = fixture.binding().recipe_sha256.into();
        assert_eq!(expected, crate::embedding_recipe_sha256(&recipe).unwrap());
    }

    #[test]
    fn source_index_recipe_and_staged_changes_permanently_invalidate() {
        for relative in [
            "source/original.txt",
            "source/added.txt",
            "index/generation.json",
            "index/recipe.json",
            "staged",
        ] {
            let fixture = Fixture::new();
            let (_, policy) = policy();
            let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
            let id = Uuid::new_v4();
            let pack = store.lock(&policy, id).unwrap();
            let current = fixture.freeze(&pack);
            pack.accept(&current).unwrap();
            let changed = if relative == "staged" {
                pack.generation_path(&current)
                    .join("payload/document-0001.txt")
            } else {
                fixture.0.join(relative)
            };
            let original = fs::read(&changed).ok();
            fs::write(&changed, "changed").unwrap();
            stale(pack.check_accepted(&current));
            match original {
                Some(bytes) => fs::write(&changed, bytes).unwrap(),
                None => fs::remove_file(&changed).unwrap(),
            }
            drop(pack);
            let pack = store.lock(&policy, id).unwrap();
            stale(pack.accept(&current));
            let replacement = fixture.freeze(&pack);
            assert_ne!(current.generation, replacement.generation);
            stale(pack.check_accepted(&current));
            pack.accept(&replacement).unwrap();
        }
    }

    #[test]
    fn rebuilding_never_inherits_acceptance_or_completed_transfer() {
        let fixture = Fixture::new();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let pack = store.lock(&policy, Uuid::new_v4()).unwrap();
        let first = fixture.freeze(&pack);
        pack.accept(&first).unwrap();
        let intent = pack
            .record_transfer_intent(&first, digest(&"neutral-destination").unwrap())
            .unwrap();
        assert_eq!(pack.uncertain_transfers(&first).unwrap().len(), 1);
        let fingerprint = digest(&"actual destination inventory").unwrap();
        let completed = pack
            .record_completed_transfer(&intent, fingerprint.clone())
            .unwrap();
        assert_eq!(
            completed.completed_transfer_fingerprint,
            Some(fingerprint.clone())
        );
        assert_eq!(
            pack.completed_transfer(&intent)
                .unwrap()
                .completed_transfer_fingerprint,
            Some(fingerprint.clone())
        );
        pack.record_completed_transfer(&intent, fingerprint)
            .unwrap();
        assert!(pack
            .record_completed_transfer(&intent, digest(&"conflict").unwrap())
            .is_err());
        assert!(pack.uncertain_transfers(&first).unwrap().is_empty());
        let id = pack.pack_id;
        drop(pack);
        let pack = store.lock(&policy, id).unwrap();
        assert!(pack
            .completed_transfer(&intent)
            .unwrap()
            .completed_transfer_fingerprint
            .is_some());
        let second = fixture.freeze(&pack);
        stale(pack.check_accepted(&first));
        let accepted = pack.accept(&second).unwrap();
        assert!(accepted.completed_transfer_fingerprint.is_none());
    }

    #[test]
    fn uncertain_promotion_evidence_survives_policy_stop_and_restart() {
        let fixture = Fixture::new();
        let (source, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let pack = store.lock(&policy, id).unwrap();
        let current = fixture.freeze(&pack);
        pack.accept(&current).unwrap();
        let intent = pack
            .record_transfer_intent(&current, digest(&"destination").unwrap())
            .unwrap();
        *source.0.lock().unwrap() = ManagedPolicy::Denied;
        policy.refresh();
        stale(pack.record_completed_transfer(&intent, digest(&"promoted?").unwrap()));
        // Evidence reads deliberately remain possible after a policy stop.
        assert_eq!(
            pack.uncertain_transfers(&current).unwrap()[0].job_id,
            intent.job_id
        );
        *source.0.lock().unwrap() = ManagedPolicy::Allowed;
        policy.refresh();
        stale(pack.check_accepted(&current));
        drop(pack);
        let pack = store.lock(&policy, id).unwrap();
        assert_eq!(pack.uncertain_transfers(&current).unwrap().len(), 1);
    }

    #[test]
    fn forged_current_review_and_new_generation_refuse_old_acceptance() {
        let fixture = Fixture::new();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let pack = store.lock(&policy, Uuid::new_v4()).unwrap();
        let current = fixture.freeze(&pack);
        let mut forged = current.clone();
        forged.review_hash = digest(&"forged").unwrap();
        stale(pack.accept(&forged));
        forged = current.clone();
        forged.pack_id = Uuid::new_v4();
        stale(pack.accept(&forged));
        pack.accept(&current).unwrap();
        fixture.freeze(&pack);
        stale(pack.check_accepted(&current));
    }

    #[test]
    #[cfg(unix)]
    fn private_storage_rejects_overlap_links_and_shared_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let fixture = Fixture::new();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("source/reviews")).unwrap();
        let pack = store.lock(&policy, Uuid::new_v4()).unwrap();
        let binding = fixture.binding();
        let review = ListingReview {
            estate: None,
            schema_version: ReviewVersion::V1,
            pack_id: pack.pack_id,
            staged_artifacts: vec![],
            metadata_inventory_schema_version: 1,
            metadata_inventory: Vec::new(),
            projection_inventory: Vec::new(),
            source_revision: String::new(),
            index_revision: String::new(),
            embedding_recipe_sha256: digest(&"recipe").unwrap(),
            warnings: vec![],
            exclusions: vec![],
            accepted_review_hash: None,
            completed_transfer_fingerprint: None,
        };
        assert!(pack
            .freeze(binding, review, &fixture.0.join("rebuilt"))
            .is_err());
        symlink(fixture.0.join("source"), fixture.0.join("linked")).unwrap();
        assert!(ReviewStore::open(&fixture.0.join("linked")).is_err());
        symlink(
            fixture.0.join("source/original.txt"),
            fixture.0.join("rebuilt/link.txt"),
        )
        .unwrap();
        assert!(tree(&fixture.0.join("rebuilt")).is_err());
        fs::set_permissions(
            fixture.0.join("source/reviews"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(ReviewStore::open(&fixture.0.join("source/reviews")).is_err());
    }

    #[test]
    fn oversized_inputs_and_excessive_depth_block_instead_of_truncating_inventory() {
        let fixture = Fixture::new();
        let large = fixture.0.join("rebuilt/large.bin");
        File::create(&large)
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert!(tree(&fixture.0.join("rebuilt")).is_err());
        fs::remove_file(large).unwrap();
        let mut path = fixture.0.join("rebuilt");
        for _ in 0..64 {
            path.push("nested");
            private_directory(&path).unwrap();
        }
        fs::write(path.join("hidden.txt"), "must not be silently skipped").unwrap();
        assert!(tree(&fixture.0.join("rebuilt")).is_err());
    }

    #[test]
    fn corrupt_committed_records_and_torn_heads_fail_closed() {
        let fixture = Fixture::new();
        let (_, policy) = policy();
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let pack = store.lock(&policy, Uuid::new_v4()).unwrap();
        let current = fixture.freeze(&pack);
        pack.accept(&current).unwrap();
        let record = pack.generation_path(&current).join("generation.json");
        let original = fs::read(&record).unwrap();
        fs::write(&record, "{").unwrap();
        stale(pack.check_accepted(&current));
        fs::write(&record, original).unwrap();
        // A partial head from a crash is invisible; a damaged committed head
        // refuses all work instead of selecting an older accepted generation.
        fs::write(pack.path.join("head-00000000000000000001.partial"), "{").unwrap();
        pack.check_accepted(&current).unwrap();
        fs::write(pack.path.join("head-00000000000000000001.json"), "{").unwrap();
        stale(pack.check_accepted(&current));
    }

    #[test]
    fn per_pack_mutex_serializes_independent_store_instances_but_not_policy_updates() {
        let fixture = Fixture::new();
        let (source, policy) = policy();
        let policy = Arc::new(policy);
        let store = ReviewStore::open(&fixture.0.join("reviews")).unwrap();
        let id = Uuid::new_v4();
        let pack = store.lock(&policy, id).unwrap();
        let path = store.root.clone();
        let other_policy = policy.clone();
        let (started, received) = std::sync::mpsc::channel();
        let (locked, acquired) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let store = ReviewStore::open(&path).unwrap();
            started.send(()).unwrap();
            let result = store.lock(&other_policy, id);
            locked.send(result.is_ok()).unwrap();
        });
        received.recv().unwrap();
        assert!(acquired
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_err());
        *source.0.lock().unwrap() = ManagedPolicy::Denied;
        policy.refresh();
        // Cancellation cannot depend on the holder releasing its mutex.
        assert!(!acquired
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap());
        drop(pack);
        worker.join().unwrap();
    }
}
use crate::sanitize::{
    EstateReadbackContext, EstateReadbackScans, EstateReleaseTarget, EstateReviewDecision,
    EstateSurface,
};
use rusqlite::{named_params, params, Connection, OptionalExtension};
use vz_core::estate_inventory::{self as estate, Completeness, Event, Row, Status};

use vz_core::estate_scan::{self, Locale as ScanLocale, ScanRevision};

const ESTATE_DECISIONS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS estate_scan_decisions_v2 (
    item_id INTEGER NOT NULL, finding TEXT NOT NULL, target TEXT NOT NULL,
    source_sha256 TEXT NOT NULL, output_sha256 TEXT NOT NULL, decision TEXT NOT NULL,
    PRIMARY KEY(item_id,finding,target,source_sha256,output_sha256)
);";

pub struct EstateScanRun {
    pub generation: Uuid,
    pub run: Uuid,
    pub locale: ScanLocale,
    pub worker: PathBuf,
    pub runtime: PathBuf,
    pub pdfium: Option<PathBuf>,
}

type EstateScanner<'a> = dyn Fn(
        &Path,
        estate_scan::EstateScanJob,
        &dyn Fn() -> Result<()>,
    ) -> Result<estate_scan::EstateScanResult>
    + 'a;

// Inventory item IDs are positive. Item zero stores the scanner configuration
// for the run and provides the revision for Card and Listing fields.
fn estate_run_source_revision(generation: Uuid, run: Uuid) -> String {
    estate_scan::hash(format!("{generation}/{run}").as_bytes())
}

pub struct EstateItemScan {
    pub run: Uuid,
    pub revision: ScanRevision,
    pub findings: Vec<estate_scan::Finding>,
}

#[derive(Default, Serialize)]
pub struct EstateScanPage {
    run: Option<String>,
    state: String,
    findings: u64,
    exclusions: u64,
    scanned_items: u64,
    rows: Vec<EstateScanEntry>,
    next_cursor: Option<i64>,
}

#[derive(Serialize)]
struct EstateScanEntry {
    id: i64,
    item_id: i64,
    entity: Option<estate_scan::Entity>,
    location: Option<String>,
    reason: Option<String>,
}

const ESTATE_PAGE_SIZE: i64 = 100;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstateFilters {
    root_id: Option<i64>,
    kind: Option<estate::Kind>,
    status: Option<Status>,
    folder: Option<String>,
    format: Option<String>,
    content_from: Option<i64>,
    content_to: Option<i64>,
    folder_cursor: Option<(i64, String)>,
    format_cursor: Option<String>,
}

#[derive(Serialize)]
pub struct EstateRoot {
    root_id: i64,
    path: PathBuf,
    state: Completeness,
    walk: Completeness,
    reason: Option<Status>,
}

#[derive(Serialize)]
pub struct EstateTotals {
    physical_files: u64,
    physical_bytes: u64,
    unknown_sizes: u64,
    messages: u64,
    attachments: u64,
    created: (Option<i64>, Option<i64>),
    modified: (Option<i64>, Option<i64>),
    content: (Option<i64>, Option<i64>),
    by_format: Vec<EstateGroup>,
    by_folder: Vec<EstateGroup>,
    next_format: Option<String>,
    next_folder: Option<(i64, String)>,
}

#[derive(Serialize)]
struct EstateGroup {
    root_id: i64,
    name: String,
    files: u64,
    bytes: u64,
    unknown_sizes: u64,
}

#[derive(Serialize)]
pub struct EstatePage {
    generation: Uuid,
    version: u32,
    roots: Vec<EstateRoot>,
    rows: Vec<EstateEntry>,
    traversals: Vec<estate::Traversal>,
    next_cursor: Option<i64>,
    totals: EstateTotals,
}

#[derive(Serialize)]
struct EstateEntry {
    #[serde(flatten)]
    row: Row,
    source_path: Option<String>,
}

fn enum_value(value: impl Serialize) -> Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(value) => Ok(value),
        _ => anyhow::bail!("Invalid estate inventory status"),
    }
}

fn read_enum<T: serde::de::DeserializeOwned>(value: String) -> rusqlite::Result<T> {
    serde_json::from_value(serde_json::Value::String(value)).map_err(estate_conversion)
}

fn estate_conversion(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}

impl ReviewStore {
    pub fn open_estate(root: &Path, create: bool) -> Result<Self> {
        if create {
            Self::open(root)
        } else {
            Self::open_existing(root)
        }
    }

    fn estate_directory(&self, generation: Uuid) -> PathBuf {
        self.root
            .join(format!("estate-inventory-v{}", estate::VERSION))
            .join(generation.to_string())
    }

    pub fn begin_estate_inventory(&self, generation: Uuid, roots: &[PathBuf]) -> Result<()> {
        estate::validate_inventory_roots(roots, Some(&self.root))?;
        let path = self.estate_directory(generation);
        private_directory(path.parent().context("Inventory storage path")?)?;
        ensure!(!path.try_exists()?, "Inventory already exists");
        private_directory(&path)?;
        private_file(&path.join("inventory.sqlite"))?;
        let mut db = Self::estate_database(&path)?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "PRAGMA user_version=1;
             CREATE TABLE inventory_roots (
               root_id INTEGER PRIMARY KEY, path TEXT NOT NULL, revision TEXT,
               state TEXT NOT NULL, reason TEXT
             );
             CREATE TABLE inventory_rows (
               inventory_generation TEXT NOT NULL, item_id INTEGER NOT NULL,
               root_id INTEGER NOT NULL, parent_id INTEGER, kind TEXT NOT NULL, folder TEXT NOT NULL,
               format TEXT NOT NULL, size INTEGER, created INTEGER, modified INTEGER,
               content_date INTEGER, status TEXT NOT NULL, payload TEXT NOT NULL,
               PRIMARY KEY(inventory_generation,item_id),
               FOREIGN KEY(root_id) REFERENCES inventory_roots(root_id),
               FOREIGN KEY(inventory_generation,parent_id) REFERENCES inventory_rows(inventory_generation,item_id)
             );
             CREATE INDEX inventory_physical_by_format ON inventory_rows(format) WHERE kind='physical_file';
             CREATE INDEX inventory_physical_by_folder ON inventory_rows(root_id,folder) WHERE kind='physical_file';
             CREATE TABLE inventory_traversals (
               root_id INTEGER NOT NULL, item_id INTEGER NOT NULL, walk TEXT NOT NULL, reason TEXT,
               PRIMARY KEY(root_id,item_id), FOREIGN KEY(root_id) REFERENCES inventory_roots(root_id)
             );",
        )?;
        for (index, root) in roots.iter().enumerate() {
            let id = index as i64 + 1;
            tx.execute(
                "INSERT INTO inventory_roots VALUES (?1,?2,NULL,'pending',NULL)",
                params![
                    id,
                    root.to_str()
                        .context("Inventory root must be a Unicode path")?
                ],
            )?;
            tx.execute(
                "INSERT INTO inventory_traversals VALUES (?1,0,'pending',NULL)",
                [id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn estate_database(path: &Path) -> Result<Connection> {
        plain_directory(path)?;
        check_private(path)?;
        let database = path.join("inventory.sqlite");
        check_regular(&database)?;
        check_private(&database)?;
        let conn =
            Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        Ok(conn)
    }

    fn open_estate_database(&self, generation: Uuid) -> Result<Connection> {
        let db = Self::estate_database(&self.estate_directory(generation))?;
        let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        ensure!(version == estate::VERSION, "Unsupported inventory version");
        Ok(db)
    }

    pub fn run_estate_inventory(
        &self,
        generation: Uuid,
        roots: &[PathBuf],
        worker: PathBuf,
        pdfium: Option<PathBuf>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let db = self.open_estate_database(generation)?;
        let scratch = tempfile::tempdir_in(self.estate_directory(generation))?;
        let projector = estate::Projector::new(worker, pdfium, scratch.path().to_owned());
        self.scan_estate_inventory(&db, generation, roots, &projector, check)
    }

    fn scan_estate_inventory(
        &self,
        db: &Connection,
        generation: Uuid,
        roots: &[PathBuf],
        projector: &estate::Projector,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let generation_key = generation.to_string();
        let result = estate::scan(roots, Some(&self.root), projector, check, &mut |event| {
            check()?;
            Self::record_estate_event(db, &generation_key, event)
        });
        Self::interrupt_estate(db)?;
        result
    }

    fn record_estate_event(db: &Connection, generation: &str, event: Event) -> Result<()> {
        match event {
            Event::Row(row) => {
                let tx = db.unchecked_transaction()?;
                tx.execute(
                    "INSERT INTO inventory_rows VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                    params![generation, row.item_id, row.root_id, row.parent_id, enum_value(row.kind)?,
                        row.folder, row.format, row.size, row.created, row.modified, row.content_date,
                        enum_value(row.status)?, serde_json::to_string(&row)?],
                )?;
                if row.status == Status::Container || row.kind == estate::Kind::Message {
                    tx.execute(
                        "INSERT INTO inventory_traversals VALUES (?1,?2,'pending',NULL)",
                        params![row.root_id, row.item_id],
                    )?;
                }
                tx.commit()?;
            }
            Event::Traversal(traversal) => {
                db.execute("INSERT INTO inventory_traversals VALUES (?1,?2,?3,?4)
                    ON CONFLICT(root_id,item_id) DO UPDATE SET walk=excluded.walk,reason=excluded.reason",
                    params![traversal.root_id, traversal.item_id.unwrap_or(0), enum_value(traversal.walk)?,
                        traversal.reason.map(enum_value).transpose()?])?;
            }
            Event::Root {
                root_id,
                root_revision,
                state,
                reason,
            } => {
                db.execute("UPDATE inventory_roots SET revision=?2,state=?3,reason=?4 WHERE root_id=?1 AND state='pending'",
                    params![root_id, root_revision, enum_value(state)?, reason.map(enum_value).transpose()?])?;
            }
        }
        Ok(())
    }

    fn interrupt_estate(db: &Connection) -> Result<()> {
        let tx = db.unchecked_transaction()?;
        tx.execute("UPDATE inventory_roots SET state='incomplete',reason='interrupted' WHERE state='pending'", [])?;
        tx.execute("UPDATE inventory_traversals SET walk='incomplete',reason='interrupted' WHERE walk='pending'", [])?;
        tx.commit()?;
        Ok(())
    }

    fn stale_estate_scope(db: &Connection, root_id: i64, item_id: Option<i64>) -> Result<()> {
        let tx = db.unchecked_transaction()?;
        tx.execute("UPDATE inventory_roots SET state='incomplete',reason='source_changed' WHERE root_id=?1", [root_id])?;
        tx.execute(
            "INSERT INTO inventory_traversals VALUES (?1,?2,'incomplete','source_changed')
            ON CONFLICT(root_id,item_id) DO UPDATE SET walk=excluded.walk,reason=excluded.reason",
            params![root_id, item_id.unwrap_or(0)],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn estate_inventory_page(
        &self,
        generation: Uuid,
        cursor: Option<i64>,
        filters: EstateFilters,
        active: bool,
    ) -> Result<EstatePage> {
        let db = self.open_estate_database(generation)?;
        ensure!(
            cursor.is_none_or(|value| value >= 0),
            "Invalid inventory cursor"
        );
        if !active {
            Self::interrupt_estate(&db)?;
            self.refresh_estate_roots(&db)?;
        }
        // A live page must observe rows, totals and completion at the same
        // point. Otherwise a final root status can hide rows written after
        // the page's first query, and polling would stop on a partial view.
        let snapshot = active.then(|| db.unchecked_transaction()).transpose()?;
        let kind = filters.kind.map(enum_value).transpose()?;
        let status = filters.status.map(enum_value).transpose()?;
        let mut rows = {
            let mut query = db.prepare(
                "SELECT payload FROM inventory_rows WHERE item_id > :cursor
                 AND (:root IS NULL OR root_id=:root) AND (:kind IS NULL OR kind=:kind)
                 AND (:status IS NULL OR status=:status) AND (:folder IS NULL OR folder=:folder)
                 AND (:format IS NULL OR format=:format)
                 AND (:start IS NULL OR content_date >= :start) AND (:end IS NULL OR content_date <= :end)
                 ORDER BY item_id LIMIT 101",
            )?;
            let result = query.query_map(named_params! {
                ":cursor": cursor.unwrap_or(0), ":root": filters.root_id, ":kind": kind, ":status": status,
                ":folder": filters.folder, ":format": filters.format, ":start": filters.content_from,
                ":end": filters.content_to,
            }, |row| serde_json::from_str::<Row>(&row.get::<_, String>(0)?).map_err(estate_conversion))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            result
        };
        let next_cursor = if rows.len() > ESTATE_PAGE_SIZE as usize {
            rows.pop();
            rows.last().map(|row| row.item_id)
        } else {
            None
        };
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            let source = if active && row.relative_path.is_some() {
                None
            } else {
                Self::estate_physical_source(&db, row.item_id)?
            };
            if let Some((root, physical)) = &source {
                if !active
                    && estate::check_physical_revision(root, physical, Some(&self.root)).is_err()
                {
                    Self::stale_estate_scope(&db, row.root_id, Some(physical.item_id))?;
                }
            }
            let source_path = source.and_then(|(_, physical)| physical.relative_path);
            entries.push(EstateEntry { row, source_path });
        }
        let roots = db
            .prepare(
                "SELECT r.root_id,r.path,r.state,t.walk,r.reason FROM inventory_roots r
             JOIN inventory_traversals t ON t.root_id=r.root_id AND t.item_id=0 ORDER BY r.root_id",
            )?
            .query_map([], |r| {
                Ok(EstateRoot {
                    root_id: r.get(0)?,
                    path: PathBuf::from(r.get::<_, String>(1)?),
                    state: read_enum(r.get(2)?)?,
                    walk: read_enum(r.get(3)?)?,
                    reason: r.get::<_, Option<String>>(4)?.map(read_enum).transpose()?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut traversals = Vec::new();
        for entry in &entries {
            let row = &entry.row;
            let info = db
                .query_row(
                    "SELECT walk,reason FROM inventory_traversals WHERE root_id=?1 AND item_id=?2",
                    params![row.root_id, row.item_id],
                    |r| {
                        Ok(estate::Traversal {
                            root_id: row.root_id,
                            item_id: Some(row.item_id),
                            walk: read_enum(r.get(0)?)?,
                            reason: r.get::<_, Option<String>>(1)?.map(read_enum).transpose()?,
                        })
                    },
                )
                .optional()?;
            traversals.extend(info);
        }
        let totals = Self::estate_totals(&db, &filters)?;
        if let Some(snapshot) = snapshot {
            snapshot.commit()?;
        }
        Ok(EstatePage {
            generation,
            version: estate::VERSION,
            roots,
            rows: entries,
            traversals,
            next_cursor,
            totals,
        })
    }

    fn refresh_estate_roots(&self, db: &Connection) -> Result<()> {
        let mut select = db.prepare("SELECT root_id,path,revision FROM inventory_roots WHERE revision IS NOT NULL AND COALESCE(reason,'')!='source_changed'")?;
        let roots = select
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, path, expected) in roots {
            if estate::root_revision(Path::new(&path), Some(&self.root))
                .ok()
                .as_deref()
                != Some(&expected)
            {
                Self::stale_estate_scope(db, id, None)?;
            }
        }
        Ok(())
    }

    fn estate_physical_source(db: &Connection, item_id: i64) -> Result<Option<(PathBuf, Row)>> {
        // The parent chain is generation-local. Walk through encapsulated
        // messages to the physical container, without returning directory rows
        // above it as the source for a child.
        db.query_row(
            "WITH RECURSIVE ancestry(id,parent,root,kind,payload) AS (
               SELECT item_id,parent_id,root_id,kind,payload FROM inventory_rows WHERE item_id=?1
               UNION ALL
               SELECT i.item_id,i.parent_id,i.root_id,i.kind,i.payload FROM inventory_rows i
               JOIN ancestry a ON i.item_id=a.parent WHERE a.kind IN ('message','attachment')
                 OR (a.kind='skipped_entry' AND json_extract(a.payload,'$.relative_path') IS NULL)
             )
             SELECT r.path,a.payload FROM ancestry a JOIN inventory_roots r ON a.root=r.root_id
             WHERE a.kind='physical_file'
               OR (a.kind='skipped_entry' AND json_extract(a.payload,'$.relative_path') IS NOT NULL) LIMIT 1",
            [item_id],
            |r| {
                Ok((
                    PathBuf::from(r.get::<_, String>(0)?),
                    serde_json::from_str(&r.get::<_, String>(1)?).map_err(estate_conversion)?,
                ))
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// The selection and scan stages use this fence before reading inventory
    /// sources. Drift is durable, so reverting a path cannot revive a snapshot.
    pub fn estate_item_projection(
        &self,
        generation: Uuid,
        item_id: i64,
        expected_revision: &str,
        worker: PathBuf,
        pdfium: Option<PathBuf>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<estate::Extraction> {
        check()?;
        let db = self.open_estate_database(generation)?;
        self.refresh_estate_roots(&db)?;
        let (root, physical) =
            Self::estate_physical_source(&db, item_id)?.ok_or(ListingError::StaleGeneration)?;
        let state: String = db.query_row(
            "SELECT state FROM inventory_roots WHERE root_id=?1",
            [physical.root_id],
            |r| r.get(0),
        )?;
        ensure!(state == "complete", ListingError::StaleGeneration);
        let item: Row = db.query_row(
            "SELECT payload FROM inventory_rows WHERE item_id=?1",
            [item_id],
            |r| serde_json::from_str(&r.get::<_, String>(0)?).map_err(estate_conversion),
        )?;
        ensure!(
            item.source_revision.as_deref() == Some(expected_revision),
            ListingError::StaleGeneration
        );
        ensure!(
            matches!(item.status, Status::Extracted | Status::NeedsOcr),
            "Inventory item is excluded"
        );
        let scratch = tempfile::tempdir_in(self.estate_directory(generation))?;
        let projector = estate::Projector::new(worker, pdfium, scratch.path().to_owned());
        let result =
            estate::read_projection(&root, &physical, &item, &projector, Some(&self.root), check);
        if estate::check_physical_revision(&root, &physical, Some(&self.root)).is_err() {
            Self::stale_estate_scope(&db, item.root_id, Some(physical.item_id))?;
            return Err(ListingError::StaleGeneration.into());
        }
        self.refresh_estate_roots(&db)?;
        let state: String = db.query_row(
            "SELECT state FROM inventory_roots WHERE root_id=?1",
            [physical.root_id],
            |r| r.get(0),
        )?;
        ensure!(state == "complete", ListingError::StaleGeneration);
        result
    }

    pub fn begin_estate_scan(&self, generation: Uuid, run: Uuid, locale: ScanLocale) -> Result<()> {
        let db = self.open_estate_database(generation)?;
        self.refresh_estate_scan_scope(&db)?;
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS estate_scan_v1 (
               run TEXT PRIMARY KEY, locale TEXT NOT NULL, state TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS estate_scan_items_v1 (
               item_id INTEGER PRIMARY KEY, revision TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS estate_scan_report_v1 (
               id INTEGER PRIMARY KEY, item_id INTEGER NOT NULL,
               finding TEXT, reason TEXT, CHECK ((finding IS NULL) != (reason IS NULL))
             );
             CREATE INDEX IF NOT EXISTS estate_scan_report_item_v1 ON estate_scan_report_v1(item_id);
             DROP TABLE IF EXISTS estate_scan_decisions_v1;
             DELETE FROM estate_scan_report_v1;
             DELETE FROM estate_scan_items_v1;
             DELETE FROM estate_scan_v1;",
        )?;
        tx.execute_batch(ESTATE_DECISIONS_SCHEMA)?;
        tx.execute_batch(ESTATE_AUTHORITY_SCHEMA)?;
        tx.execute("UPDATE estate_authority_v1 SET invalidated=1", [])?;
        tx.execute("DELETE FROM estate_scan_decisions_v2", [])?;
        tx.execute(
            "INSERT INTO estate_scan_v1 VALUES (?1,?2,'pending')",
            params![run.to_string(), enum_value(locale)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn check_estate_scope_complete(db: &Connection) -> Result<()> {
        // Item failures can be exclusions within a complete inventory. Root
        // state also fences write failures and wholly failed projection runs,
        // even when a folder walk completed.
        let incomplete: bool = db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM inventory_roots r
                LEFT JOIN inventory_traversals t ON t.root_id=r.root_id AND t.item_id=0
                WHERE r.state!='complete' OR t.walk IS NOT 'complete'
             )",
            [],
            |r| r.get(0),
        )?;
        ensure!(!incomplete, ListingError::StaleGeneration);
        Ok(())
    }

    fn refresh_estate_scan_scope(&self, db: &Connection) -> Result<()> {
        self.refresh_estate_roots(db)?;
        Self::check_estate_scope_complete(db)?;
        let mut query = db.prepare(
            "SELECT r.path, i.payload FROM inventory_rows i
             JOIN inventory_roots r ON r.root_id=i.root_id WHERE i.status='directory'",
        )?;
        let directories = query.query_map([], |row| {
            let path = PathBuf::from(row.get::<_, String>(0)?);
            let directory: Row =
                serde_json::from_str(&row.get::<_, String>(1)?).map_err(estate_conversion)?;
            Ok((path, directory))
        })?;
        for directory in directories {
            let (root, directory) = directory?;
            if directory.source_revision.is_none()
                || estate::check_physical_revision(&root, &directory, Some(&self.root)).is_err()
            {
                Self::stale_estate_scope(db, directory.root_id, Some(directory.item_id))?;
                return Err(ListingError::StaleGeneration.into());
            }
        }
        Ok(())
    }

    pub fn run_estate_scan(
        &self,
        job: EstateScanRun,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.run_estate_scan_with(job, check, &|worker, request, check| {
            vz_core::worker::run_estate_scan(worker, request, check)
        })
    }

    fn run_estate_scan_with(
        &self,
        job: EstateScanRun,
        check: &dyn Fn() -> Result<()>,
        scan: &EstateScanner<'_>,
    ) -> Result<()> {
        let db = self.open_estate_database(job.generation)?;
        let run = job.run.to_string();
        let locale = enum_value(job.locale)?;
        let run_revision = estate_scan::revision(
            &job.runtime,
            0,
            estate_run_source_revision(job.generation, job.run),
            job.locale,
        )
        .ok();
        let process = || -> Result<()> {
            check()?;
            self.refresh_estate_scan_scope(&db)?;
            let mut last = 0;
            loop {
                check()?;
                let rows = db
                    .prepare(
                        "SELECT payload FROM inventory_rows WHERE item_id>?1
                     AND status NOT IN ('container','directory','private_storage')
                     ORDER BY item_id LIMIT 100",
                    )?
                    .query_map([last], |row| {
                        serde_json::from_str::<Row>(&row.get::<_, String>(0)?)
                            .map_err(estate_conversion)
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if rows.is_empty() {
                    break;
                }
                for row in rows {
                    check()?;
                    last = row.item_id;
                    let result =
                        self.scan_estate_item(&job, run_revision.as_ref(), &row, check, scan);
                    check()?;
                    let tx = db.unchecked_transaction()?;
                    let current: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM estate_scan_v1 WHERE run=?1 AND state='pending' AND locale=?2)",
                        params![run, locale], |r| r.get(0),
                    )?;
                    ensure!(current, ListingError::StaleGeneration);
                    match result {
                        Ok(scan) => {
                            tx.execute(
                                "INSERT INTO estate_scan_items_v1 VALUES (?1,?2)",
                                params![row.item_id, serde_json::to_string(&scan.revision)?],
                            )?;
                            let mut insert = tx.prepare(
                                "INSERT INTO estate_scan_report_v1(item_id,finding) VALUES (?1,?2)",
                            )?;
                            for finding in scan.findings {
                                insert.execute(params![
                                    row.item_id,
                                    serde_json::to_string(&finding)?
                                ])?;
                            }
                        }
                        Err(reason) => {
                            tx.execute(
                                "INSERT INTO estate_scan_report_v1(item_id,reason) VALUES (?1,?2)",
                                params![row.item_id, reason],
                            )?;
                        }
                    }
                    tx.commit()?;
                }
            }
            check()?;
            self.refresh_estate_scan_scope(&db)
        };
        let result = process();
        let state = match &result {
            Ok(()) => "complete",
            Err(error)
                if matches!(
                    error.downcast_ref::<ListingError>(),
                    Some(ListingError::StaleGeneration)
                ) =>
            {
                "stale"
            }
            Err(_) => "interrupted",
        };
        let tx = db.unchecked_transaction()?;
        let updated = tx.execute(
            "UPDATE estate_scan_v1 SET state=?2 WHERE run=?1 AND state='pending' AND locale=?3",
            params![run, state, locale],
        )?;
        if result.is_ok() {
            ensure!(updated == 1, ListingError::StaleGeneration);
            if let Some(revision) = run_revision {
                tx.execute(
                    "INSERT INTO estate_scan_items_v1 VALUES (0,?1)",
                    [serde_json::to_string(&revision)?],
                )?;
            }
        }
        tx.commit()?;
        result
    }

    fn scan_estate_item(
        &self,
        job: &EstateScanRun,
        run_revision: Option<&ScanRevision>,
        row: &Row,
        check: &dyn Fn() -> Result<()>,
        scan: &EstateScanner<'_>,
    ) -> std::result::Result<estate_scan::EstateScanResult, &'static str> {
        if row.status != Status::Extracted {
            return Err(row.status.reason());
        }
        let source = row
            .source_revision
            .as_deref()
            .ok_or("Source revision unavailable")?;
        let mut revision = run_revision
            .cloned()
            .ok_or("Offline scan runtime or model set unavailable")?;
        revision.item_id = row.item_id;
        revision.source_revision = source.to_owned();
        let projection = self
            .estate_item_projection(
                job.generation,
                row.item_id,
                source,
                job.worker.clone(),
                job.pdfium.clone(),
                check,
            )
            .map_err(|_| "Could not verify or extract this source")?;
        if projection.status != Status::Extracted {
            return Err(projection.status.reason());
        }
        let request =
            estate_scan::EstateScanJob::from_projection(job.runtime.clone(), revision, projection)
                .map_err(|_| "Scan input is ambiguous or exceeds resource limits")?;
        let response = scan(&job.worker, request, check).map_err(|error| {
            let reason = error.to_string();
            if reason.contains("MEMORY_LIMIT") {
                "Offline scan exceeded the memory budget"
            } else if reason == "ESTATE_SCAN_MEMORY_ACCOUNTING_UNAVAILABLE" {
                "Offline scanner memory accounting unavailable"
            } else if reason.contains("worker timeout") {
                "Offline scan timed out"
            } else if reason == "ESTATE_SCAN_RUNTIME_UNAVAILABLE" {
                "Offline scan runtime or model set unavailable"
            } else {
                "Offline scanner did not return a complete valid result"
            }
        })?;
        let db = self
            .open_estate_database(job.generation)
            .map_err(|_| "Private scan store unavailable")?;
        self.check_estate_scan_source(&db, row.item_id)
            .map_err(|_| Status::SourceChanged.reason())?;
        Ok(response)
    }

    fn check_estate_scan_source(&self, db: &Connection, item_id: i64) -> Result<()> {
        let (root, physical) =
            Self::estate_physical_source(db, item_id)?.ok_or(ListingError::StaleGeneration)?;
        if estate::check_physical_revision(&root, &physical, Some(&self.root)).is_err() {
            Self::stale_estate_scope(db, physical.root_id, Some(physical.item_id))?;
            return Err(ListingError::StaleGeneration.into());
        }
        Ok(())
    }

    pub fn estate_scan_page(
        &self,
        generation: Uuid,
        cursor: Option<i64>,
        active_run: Option<Uuid>,
        runtime: &Path,
    ) -> Result<EstateScanPage> {
        let db = self.open_estate_database(generation)?;
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='estate_scan_v1')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(EstateScanPage::default());
        }
        let (run, locale, mut state): (String, ScanLocale, String) =
            db.query_row("SELECT run, locale, state FROM estate_scan_v1", [], |row| {
                Ok((row.get(0)?, read_enum(row.get(1)?)?, row.get(2)?))
            })?;
        if state == "pending" && Some(run.parse()?) != active_run {
            db.execute(
                "UPDATE estate_scan_v1 SET state='interrupted' WHERE run=?1 AND state='pending'",
                [&run],
            )?;
            state = "interrupted".to_owned();
        }
        if state == "complete" && self.refresh_estate_scan_scope(&db).is_err() {
            state = "stale".to_owned();
        }
        if state == "complete" {
            // Validate one physical source per path, including the parents of mail children.
            let mut statement = db.prepare(
                "SELECT payload FROM inventory_rows WHERE kind='physical_file'
                 AND json_extract(payload,'$.source_revision') IS NOT NULL",
            )?;
            let physicals = statement.query_map([], |r| {
                serde_json::from_str::<Row>(&r.get::<_, String>(0)?).map_err(estate_conversion)
            })?;
            for row in physicals {
                if self.check_estate_scan_source(&db, row?.item_id).is_err() {
                    state = "stale".to_owned();
                    break;
                }
            }
            let recorded: Option<ScanRevision> = db
                .query_row(
                    "SELECT revision FROM estate_scan_items_v1 ORDER BY item_id LIMIT 1",
                    [],
                    |row| {
                        serde_json::from_str(&row.get::<_, String>(0)?).map_err(estate_conversion)
                    },
                )
                .optional()?;
            if let Some(recorded) = recorded {
                if estate_scan::revision(
                    runtime,
                    recorded.item_id,
                    recorded.source_revision.clone(),
                    locale,
                )
                .ok()
                .as_ref()
                    != Some(&recorded)
                {
                    state = "stale".to_owned();
                }
            }
        }
        if state == "stale" {
            db.execute(
                "UPDATE estate_scan_v1 SET state='stale' WHERE run=?1 AND state='complete'",
                [&run],
            )?;
        }
        let mut page = EstateScanPage {
            run: Some(run),
            state,
            ..Default::default()
        };
        if page.state != "complete" {
            return Ok(page);
        }
        (page.findings, page.exclusions, page.scanned_items) = db.query_row(
            "SELECT COUNT(finding), COUNT(reason), (SELECT COUNT(*) FROM estate_scan_items_v1 WHERE item_id>0)
             FROM estate_scan_report_v1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let mut query = db.prepare(
            "SELECT id,item_id,finding,reason FROM estate_scan_report_v1 WHERE id>?1 ORDER BY id LIMIT ?2",
        )?;
        let mut rows = query.query(params![cursor.unwrap_or(0), ESTATE_PAGE_SIZE + 1])?;
        while let Some(row) = rows.next()? {
            if page.rows.len() == ESTATE_PAGE_SIZE as usize {
                page.next_cursor = page.rows.last().map(|row| row.id);
                break;
            }
            let finding: Option<estate_scan::Finding> = row
                .get::<_, Option<String>>(2)?
                .map(|value| serde_json::from_str(&value))
                .transpose()?;
            page.rows.push(EstateScanEntry {
                id: row.get(0)?,
                item_id: row.get(1)?,
                entity: finding.as_ref().map(|finding| finding.entity),
                location: finding.map(|finding| finding.location),
                reason: row.get(3)?,
            });
        }
        Ok(page)
    }

    pub fn estate_item_scan(
        &self,
        generation: Uuid,
        item_id: i64,
        runtime: &Path,
    ) -> Result<EstateItemScan> {
        let db = self.open_estate_database(generation)?;
        self.refresh_estate_scan_scope(&db)?;
        self.check_estate_scan_source(&db, item_id)?;
        let tx = db.unchecked_transaction()?;
        let (run, revision) = Self::current_estate_scan(&tx, generation, item_id, runtime)?;
        let mut query = tx.prepare(
            "SELECT finding FROM estate_scan_report_v1 WHERE item_id=?1 AND finding IS NOT NULL ORDER BY id",
        )?;
        let findings = query
            .query_map([item_id], |row| {
                serde_json::from_str(&row.get::<_, String>(0)?).map_err(estate_conversion)
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(EstateItemScan {
            run,
            revision,
            findings,
        })
    }

    fn current_estate_scan(
        db: &Connection,
        generation: Uuid,
        item_id: i64,
        runtime: &Path,
    ) -> Result<(Uuid, ScanRevision)> {
        let run: Uuid = db
            .query_row(
                "SELECT run FROM estate_scan_v1 WHERE state='complete'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .ok_or(ListingError::StaleGeneration)?
            .parse()?;
        let revision: String = db
            .query_row(
                "SELECT revision FROM estate_scan_items_v1 WHERE item_id=?1",
                [item_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(ListingError::StaleGeneration)?;
        let revision: ScanRevision = serde_json::from_str(&revision)?;
        ensure!(
            revision.item_id == item_id
                && (item_id != 0
                    || revision.source_revision == estate_run_source_revision(generation, run))
                && estate_scan::revision(
                    runtime,
                    revision.item_id,
                    revision.source_revision.clone(),
                    revision.locale
                )
                .ok()
                .as_ref()
                    == Some(&revision),
            ListingError::StaleGeneration
        );
        Ok((run, revision))
    }

    /// Card and listing fields have no physical source item. Their scan
    /// revision binds to the completed generation and current analysis run.
    pub fn estate_authored_scan_revision(
        &self,
        generation: Uuid,
        runtime: &Path,
    ) -> Result<(Uuid, ScanRevision)> {
        let db = self.open_estate_database(generation)?;
        self.refresh_estate_scan_scope(&db)?;
        Self::current_estate_scan(&db, generation, 0, runtime)
    }

    pub fn record_estate_scan_decision(
        &self,
        decision: &EstateReviewDecision,
        target: &EstateReleaseTarget,
        unit: &estate::Unit,
        decoded: Option<&str>,
        release_scan: Option<&EstateReadbackScans>,
        runtime: &Path,
    ) -> Result<()> {
        let generation = decision.generation;
        let item_id = decision.revision.item_id;
        let db = self.open_estate_database(generation)?;
        self.refresh_estate_scan_scope(&db)?;
        if item_id == 0 {
            ensure!(
                matches!(target.surface, EstateSurface::Card | EstateSurface::Listing)
                    && release_scan.is_some(),
                ListingError::StaleGeneration
            );
        } else {
            self.check_estate_scan_source(&db, item_id)?;
        }
        let tx = db.unchecked_transaction()?;
        let (run, revision) = Self::current_estate_scan(&tx, generation, item_id, runtime)?;
        decision.check(generation, run, &revision, target, unit, decoded)?;
        let finding = serde_json::to_string(&decision.finding)?;
        let exists = match release_scan {
            Some(scan) => scan.contains(decision, unit),
            None => tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM estate_scan_report_v1 WHERE item_id=?1 AND finding=?2)",
                params![item_id, finding],
                |r| r.get(0),
            )?,
        };
        ensure!(exists, ListingError::StaleGeneration);
        tx.execute_batch(ESTATE_DECISIONS_SCHEMA)?;
        let changed = tx.execute(
            "INSERT INTO estate_scan_decisions_v2 VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(item_id,finding,target,source_sha256,output_sha256)
             DO UPDATE SET decision=excluded.decision
             WHERE estate_scan_decisions_v2.decision != excluded.decision",
            params![
                item_id,
                finding,
                serde_json::to_string(target)?,
                estate_scan::hash(unit.value.as_bytes()),
                decision
                    .expected_output_sha256
                    .as_deref()
                    .unwrap_or_default(),
                serde_json::to_string(decision)?,
            ],
        )?;
        if changed != 0 {
            tx.execute_batch(ESTATE_AUTHORITY_SCHEMA)?;
            tx.execute(
                "UPDATE estate_authority_v1 SET invalidated=1
                 WHERE ?1=0 OR EXISTS (SELECT 1 FROM json_each(COALESCE(
                     (SELECT h.record FROM estate_authority_current_v1 c
                      JOIN estate_authority_history_v1 h USING(revision) WHERE c.singleton=1),
                     record
                 ), '$.evidence.selected') WHERE value=?1)",
                [item_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn estate_scan_decision(
        &self,
        context: EstateReadbackContext<'_>,
        finding: &estate_scan::Finding,
        unit: &estate::Unit,
        decoded: Option<&str>,
        runtime: &Path,
    ) -> Result<Option<EstateReviewDecision>> {
        let item_id = context.revision.item_id;
        let db = self.open_estate_database(context.generation)?;
        self.refresh_estate_scan_scope(&db)?;
        if item_id != 0 {
            self.check_estate_scan_source(&db, item_id)?;
        }
        let tx = db.unchecked_transaction()?;
        let (run, revision) = Self::current_estate_scan(&tx, context.generation, item_id, runtime)?;
        ensure!(
            context.scan_run == run && context.revision == &revision,
            ListingError::StaleGeneration
        );
        let output = decoded.map(|text| estate_scan::hash(text.as_bytes()));
        let saved: Option<String> = tx.query_row(
            "SELECT decision FROM estate_scan_decisions_v2
             WHERE item_id=?1 AND finding=?2 AND target=?3 AND source_sha256=?4 AND output_sha256=?5",
            params![
                item_id, serde_json::to_string(finding)?, serde_json::to_string(context.target)?,
                estate_scan::hash(unit.value.as_bytes()),
                output.as_deref().unwrap_or_default(),
            ],
            |r| r.get(0),
        ).optional()?;
        let Some(saved) = saved else { return Ok(None) };
        let decision: EstateReviewDecision = serde_json::from_str(&saved)?;
        decision.check(
            context.generation,
            run,
            &revision,
            context.target,
            unit,
            decoded,
        )?;
        Ok(Some(decision))
    }

    fn estate_totals(db: &Connection, filters: &EstateFilters) -> Result<EstateTotals> {
        let mut totals = db.query_row(
            "SELECT COUNT(CASE WHEN kind='physical_file' THEN 1 END),
             COALESCE(SUM(CASE WHEN kind='physical_file' THEN size END),0),
             COUNT(CASE WHEN kind='physical_file' AND size IS NULL THEN 1 END),
             COUNT(CASE WHEN kind='message' THEN 1 END),COUNT(CASE WHEN kind='attachment' THEN 1 END),
             MIN(created),MAX(created),MIN(modified),MAX(modified),MIN(content_date),MAX(content_date)
             FROM inventory_rows", [], |r| Ok(EstateTotals {
                physical_files: r.get(0)?, physical_bytes: r.get(1)?, unknown_sizes: r.get(2)?,
                messages: r.get(3)?, attachments: r.get(4)?, created: (r.get(5)?, r.get(6)?),
                modified: (r.get(7)?, r.get(8)?), content: (r.get(9)?, r.get(10)?),
                by_format: Vec::new(), by_folder: Vec::new(), next_format: None, next_folder: None,
             }),
        )?;
        let group = |r: &rusqlite::Row<'_>| {
            Ok(EstateGroup {
                root_id: r.get(0)?,
                name: r.get(1)?,
                files: r.get(2)?,
                bytes: r.get(3)?,
                unknown_sizes: r.get(4)?,
            })
        };
        totals.by_format = db
            .prepare(
                "SELECT 0,format,COUNT(*),COALESCE(SUM(size),0),COUNT(*)-COUNT(size)
             FROM inventory_rows WHERE kind='physical_file' AND format > ?1
             GROUP BY format ORDER BY format LIMIT 101",
            )?
            .query_map([filters.format_cursor.as_deref().unwrap_or("")], group)?
            .collect::<rusqlite::Result<_>>()?;
        if totals.by_format.len() > ESTATE_PAGE_SIZE as usize {
            totals.by_format.pop();
            totals.next_format = totals.by_format.last().map(|g| g.name.clone());
        }
        let folder_cursor = filters
            .folder_cursor
            .as_ref()
            .map(|(root, folder)| (*root, folder.as_str()))
            .unwrap_or((0, ""));
        totals.by_folder = db
            .prepare(
                "SELECT root_id,folder,COUNT(*),COALESCE(SUM(size),0),COUNT(*)-COUNT(size)
             FROM inventory_rows WHERE kind='physical_file' AND (root_id,folder) > (?1,?2)
             GROUP BY root_id,folder ORDER BY root_id,folder LIMIT 101",
            )?
            .query_map(params![folder_cursor.0, folder_cursor.1], group)?
            .collect::<rusqlite::Result<_>>()?;
        if totals.by_folder.len() > ESTATE_PAGE_SIZE as usize {
            totals.by_folder.pop();
            totals.next_folder = totals.by_folder.last().map(|g| (g.root_id, g.name.clone()));
        }
        Ok(totals)
    }
}

#[cfg(unix)]
#[test]
fn estate_inventory_review_store_keeps_disk_and_logical_totals_and_recovers_pending_scope() {
    fn row(
        id: i64,
        root_id: i64,
        kind: estate::Kind,
        parent_id: Option<i64>,
        size: Option<u64>,
    ) -> Row {
        Row {
            item_id: id,
            root_id,
            parent_id,
            kind,
            format: if root_id == 1 { "eml" } else { "txt" }.into(),
            folder: if root_id == 1 { "folder" } else { "" }.into(),
            relative_path: (kind == estate::Kind::PhysicalFile).then(|| "file".into()),
            relative_path_hex: None,
            ordinal: None,
            size,
            created: None,
            modified: (kind == estate::Kind::PhysicalFile).then_some(20),
            content_date: (kind == estate::Kind::Message).then_some(4),
            source_revision: None,
            message_span: None,
            mime_part: Vec::new(),
            status: Status::Extracted,
            reason: Status::Extracted.reason().into(),
        }
    }

    use estate::Kind::*;
    let temporary = tempfile::tempdir().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let store = ReviewStore::open(&base.join("reviews")).unwrap();
    let generation = Uuid::new_v4();
    let roots = [base.join("first"), base.join("second")];
    store.begin_estate_inventory(generation, &roots).unwrap();
    let db = store.open_estate_database(generation).unwrap();
    let key = generation.to_string();
    for row in [
        row(1, 1, PhysicalFile, None, Some(100)),
        row(2, 1, Message, Some(1), Some(90)),
        row(3, 1, Attachment, Some(2), Some(50)),
        row(4, 1, Attachment, Some(2), Some(0)),
        row(5, 1, Attachment, Some(2), None),
        row(6, 2, PhysicalFile, None, None),
    ] {
        ReviewStore::record_estate_event(&db, &key, Event::Row(row)).unwrap();
    }
    let filters = EstateFilters {
        kind: Some(Attachment),
        root_id: Some(1),
        ..Default::default()
    };
    let page = store
        .estate_inventory_page(generation, Some(3), filters, false)
        .unwrap();
    assert_eq!(page.rows.len(), 2);
    assert_eq!(page.rows[0].row.size, Some(0));
    assert_eq!(page.rows[1].row.size, None);
    assert_eq!(page.rows[0].source_path.as_deref(), Some("file"));
    assert_eq!(
        (
            page.totals.physical_files,
            page.totals.physical_bytes,
            page.totals.unknown_sizes
        ),
        (2, 100, 1)
    );
    assert_eq!((page.totals.messages, page.totals.attachments), (1, 3));
    assert_eq!(page.totals.modified, (Some(20), Some(20)));
    assert_eq!(page.totals.content, (Some(4), Some(4)));
    assert_eq!(page.totals.by_format[0].bytes, 100);
    assert_eq!(page.totals.by_folder[1].unknown_sizes, 1);
    assert!(page
        .roots
        .iter()
        .all(|root| root.walk == Completeness::Incomplete
            && root.reason == Some(Status::Interrupted)));
}

#[cfg(unix)]
#[test]
fn review_store_estate_scan_keeps_item_failures_local() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let store = ReviewStore::open(&base.join("reviews")).unwrap();
    let root = base.join("source");
    let nested = root.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::write(root.join("message.eml"), "Subject: Fixture\n\nBody\n").unwrap();
    fs::write(
        root.join("missing-pdfium.pdf"),
        include_bytes!("../../vz-core/tests/fixtures/projection-v2.pdf"),
    )
    .unwrap();
    fs::write(root.join("image.png"), "OCR is a separate stage").unwrap();
    let generation = Uuid::new_v4();
    let worker = base.join("missing-worker");
    let roots = [root];
    store.begin_estate_inventory(generation, &roots).unwrap();
    let db = store.open_estate_database(generation).unwrap();
    let projector = estate::Projector::new(worker.clone(), None, base.clone()).with_inline_worker();
    store
        .scan_estate_inventory(&db, generation, &roots, &projector, &|| Ok(()))
        .unwrap();

    let inventory = store
        .estate_inventory_page(generation, None, EstateFilters::default(), false)
        .unwrap();
    assert_eq!(inventory.roots[0].state, Completeness::Complete);
    let failed = inventory
        .rows
        .iter()
        .find(|entry| entry.row.status == Status::WorkerFailed)
        .unwrap();
    assert!(inventory.rows.iter().any(|entry| {
        entry.row.kind == estate::Kind::Message && entry.row.status == Status::Extracted
    }));

    let run = Uuid::new_v4();
    let locale = ScanLocale::Gb;
    let runtime = base.join("missing-runtime");
    store.begin_estate_scan(generation, run, locale).unwrap();
    store
        .run_estate_scan(
            EstateScanRun {
                generation,
                run,
                locale,
                worker,
                runtime: runtime.clone(),
                pdfium: None,
            },
            &|| Ok(()),
        )
        .unwrap();
    let report = store
        .estate_scan_page(generation, None, None, &runtime)
        .unwrap();
    assert_eq!(report.state, "complete");
    assert_eq!(report.exclusions, 3);
    assert!(report.rows.iter().any(|row| {
        row.item_id == failed.row.item_id
            && row.reason.as_deref() == Some(Status::WorkerFailed.reason())
    }));
    assert!(report
        .rows
        .iter()
        .any(|row| row.reason.as_deref() == Some(Status::NeedsOcr.reason())));

    let run = Uuid::new_v4();
    store.begin_estate_scan(generation, run, locale).unwrap();
    // Change only a nested directory after the scan has started and written an exclusion.
    let new_file = nested.join("new.txt");
    let result = store.run_estate_scan(
        EstateScanRun {
            generation,
            run,
            locale,
            worker: base.join("missing-worker"),
            runtime: runtime.clone(),
            pdfium: None,
        },
        &|| {
            let has_exclusion: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM estate_scan_report_v1 WHERE reason IS NOT NULL)",
                [],
                |row| row.get(0),
            )?;
            if has_exclusion && !new_file.exists() {
                fs::write(&new_file, "Scope changed during the scan")?;
            }
            Ok(())
        },
    );
    assert!(matches!(
        result.unwrap_err().downcast_ref::<ListingError>(),
        Some(ListingError::StaleGeneration)
    ));
    assert_eq!(
        store
            .estate_scan_page(generation, None, None, &runtime)
            .unwrap()
            .state,
        "stale"
    );
}

#[cfg(unix)]
#[test]
fn estate_scan_decisions_round_trip_independent_targets_and_authored_fields() {
    use crate::sanitize::EstateDisposition;

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let store = ReviewStore::open(&base.join("reviews")).unwrap();
    let root = base.join("source");
    let nested = root.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let unit = estate::Unit {
        location: "text/1".into(),
        value: "fixture@example.com".into(),
    };
    fs::write(nested.join("fixture.txt"), &unit.value).unwrap();
    let runtime = base.join("runtime");
    fs::create_dir(&runtime).unwrap();
    fs::write(
        runtime.join("models.json"),
        r#"{"en":"sm","de":"sm","fr":"sm","nl":"sm"}"#,
    )
    .unwrap();
    let generation = Uuid::new_v4();
    let run = Uuid::new_v4();
    let locale = ScanLocale::Gb;
    let roots = [root];
    store.begin_estate_inventory(generation, &roots).unwrap();
    let db = store.open_estate_database(generation).unwrap();
    let projector = estate::Projector::new(base.join("unused"), None, base).with_inline_worker();
    store
        .scan_estate_inventory(&db, generation, &roots, &projector, &|| Ok(()))
        .unwrap();
    let item: Row = db
        .query_row(
            "SELECT payload FROM inventory_rows WHERE kind='physical_file'",
            [],
            |r| serde_json::from_str(&r.get::<_, String>(0)?).map_err(estate_conversion),
        )
        .unwrap();
    store.begin_estate_scan(generation, run, locale).unwrap();
    let revision = estate_scan::revision(
        &runtime,
        item.item_id,
        item.source_revision.unwrap(),
        locale,
    )
    .unwrap();
    let authored_revision = estate_scan::revision(
        &runtime,
        0,
        estate_run_source_revision(generation, run),
        locale,
    )
    .unwrap();
    db.execute(
        "INSERT INTO estate_scan_items_v1 VALUES (0,?1)",
        [serde_json::to_string(&authored_revision).unwrap()],
    )
    .unwrap();
    let finding = estate_scan::Finding {
        location: unit.location.clone(),
        entity: estate_scan::Entity::Email,
        start: 0,
        end: unit.value.len(),
        value_sha256: estate_scan::hash(unit.value.as_bytes()),
    };
    db.execute(
        "INSERT INTO estate_scan_items_v1 VALUES (?1,?2)",
        params![item.item_id, serde_json::to_string(&revision).unwrap()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO estate_scan_report_v1(item_id,finding) VALUES (?1,?2)",
        params![item.item_id, serde_json::to_string(&finding).unwrap()],
    )
    .unwrap();
    db.execute("UPDATE estate_scan_v1 SET state='complete'", [])
        .unwrap();

    let target = EstateReleaseTarget {
        surface: EstateSurface::DerivedPackage,
        output_id: Uuid::new_v4(),
        destination_scope: Some("reviewed private ZIP".into()),
    };
    let approved_at = chrono::Utc::now();
    let retention = EstateReviewDecision {
        generation,
        scan_run: run,
        revision: revision.clone(),
        target: target.clone(),
        finding: finding.clone(),
        expected_output_sha256: Some(finding.value_sha256.clone()),
        disposition: EstateDisposition::Retain {
            actor: "Fixture reviewer".into(),
            approved_at,
            exact_value: unit.value.clone(),
            destination_scope: "reviewed private ZIP".into(),
            disclosure_basis: "Fixture consent".into(),
        },
    };
    store
        .record_estate_scan_decision(
            &retention,
            &target,
            &unit,
            Some(&unit.value),
            None,
            &runtime,
        )
        .unwrap();
    let document = temp.path().canonicalize().unwrap().join("mandate.txt");
    fs::write(&document, b"private mandate bytes").unwrap();
    let mut inputs: EstateReviewInputs = serde_json::from_value(serde_json::json!({
        "selection":{"item_ids":[item.item_id],"destination_scope":"reviewed private ZIP"},
        "card_edits":{"description":"","source_description":""}, "sample_choice":{"mode":"none"},
    }))
    .unwrap();
    let scope = store
        .estate_authority_scope(
            generation,
            &inputs.selection.item_ids,
            &document,
            &|| Ok(()),
        )
        .unwrap();
    assert_eq!(
        scope.document_sha256,
        crate::estate_pack::hash(b"private mandate bytes").unwrap()
    );
    let review = |estate_id: &str, hash: &Sha256, inputs: &EstateReviewInputs| {
        let mandate = serde_json::from_value(serde_json::json!({
            "role":"broker", "authority_statement":"Reviewed mandate.", "estate_id":estate_id,
            "estate_name":"private estate name", "seller_name":"private seller name",
            "scope":scope.scope_ref, "valid_from":"2020-01-01", "last_valid_day":null,
            "document_ref":document, "document_sha256":hash,"scope_and_basis_attested":true,
        }))
        .unwrap();
        let custody = (0..scope.source_count)
            .map(|source| EstateCustodyEntry {
                source,
                received_on: "2020-01-01".parse().unwrap(),
                action: format!("received for {estate_id}"),
                actor: "reviewer".into(),
                recorded_at: "2020-01-01T00:00:00Z".parse().unwrap(),
            })
            .collect();
        store.review_estate_authority(generation, mandate, custody, inputs, &runtime, &|| Ok(()))
    };
    let hash = &scope.document_sha256;
    let incorrect = crate::estate_pack::hash(b"different document").unwrap();
    assert!(review("private-estate", &incorrect, &inputs).is_err());
    let first = review("private-estate", hash, &inputs).unwrap();
    let corrected = review("corrected-estate", hash, &inputs).unwrap();
    let candidates = store
        .estate_candidates(generation, &inputs.selection.item_ids, &runtime, &|| Ok(()))
        .unwrap();
    let staged = |revision, inputs: &EstateReviewInputs| {
        store.estate_authority_for_stage(generation, revision, inputs, &candidates, &|| Ok(()))
    };
    assert!(staged(&first.stamp.revision, &inputs).is_err());
    let latest = staged(&corrected.stamp.revision, &inputs).unwrap();
    assert_eq!(latest.evidence.mandate.estate_id, "corrected-estate");
    for (revision, action) in [
        (&first.stamp.revision, "received for private-estate"),
        (&corrected.stamp.revision, "received for corrected-estate"),
    ] {
        let record: String = db
            .query_row(
                "SELECT record FROM estate_authority_history_v1 WHERE revision=?1",
                [revision.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        let record: LocalAuthority = serde_json::from_str(&record).unwrap();
        assert_eq!(&record.review.stamp.revision, revision);
        assert_eq!(record.evidence.custody[0].action, action);
        assert_eq!(record.evidence.custody[0].actor, "reviewer");
        assert_eq!(
            record.evidence.custody[0].received_on.to_string(),
            "2020-01-01"
        );
    }
    db.execute("UPDATE inventory_roots SET revision='edited-revision'", [])
        .unwrap();
    let error = store
        .check_mandate_scope(&db, &latest.evidence.mandate, &|| Ok(()))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "The mandate contains an unknown inventory revision"
    );
    let original = latest
        .evidence
        .mandate
        .scope
        .iter()
        .find(|e| e.kind == EstateScopeKind::Source)
        .unwrap();
    db.execute(
        "UPDATE inventory_roots SET revision=?1 WHERE root_id=?2",
        params![original.revision, original.id],
    )
    .unwrap();
    inputs.card_edits.description.push_str("edited");
    assert!(staged(&corrected.stamp.revision, &inputs).is_err());
    inputs.card_edits.description.clear();
    inputs.sample_choice = crate::estate_pack::SampleChoice::Standalone {
        item_id: item.item_id,
        table: None,
    };
    assert!(staged(&corrected.stamp.revision, &inputs).is_err());
    inputs.sample_choice = crate::estate_pack::SampleChoice::None;
    inputs.selection.item_ids.insert(5000);
    assert!(staged(&corrected.stamp.revision, &inputs).is_err());
    inputs.selection.item_ids.remove(&5000);
    fs::write(&document, b"private mandate edit!").unwrap();
    assert!(staged(&corrected.stamp.revision, &inputs).is_err());
    fs::write(&document, b"private mandate bytes").unwrap();
    assert!(staged(&corrected.stamp.revision, &inputs).is_err());
    if crate::listing_policy::estate_broker_preview_on() {
        let policy = crate::listing_policy::system();
        let stage_fixture =
            |authority: EstateAuthorityReview, change: fn(&mut crate::estate_pack::DataCard)| {
                let candidates = store
                    .estate_candidates(generation, &inputs.selection.item_ids, &runtime, &|| Ok(()))
                    .unwrap();
                frozen_estate_authority_fixture(
                    &store, policy, generation, &runtime, candidates, authority, change,
                )
            };
        let destination = temp.path().canonicalize().unwrap().join("destination");
        fs::create_dir(&destination).unwrap();
        use crate::listing_commands::{
            estate_accept, estate_load, estate_transfer, EstateDestination,
        };
        for invalid_now in [
            "2019-12-31T23:59:59Z".parse().unwrap(),
            store
                .estate_now()
                .checked_add_months(chrono::Months::new(13))
                .unwrap(),
        ] {
            for transfer in [false, true] {
                let authority = review("private-estate", hash, &inputs).unwrap();
                let staged = stage_fixture(authority, |_| {});
                assert!(estate_load(policy, &store, &staged).is_ok());
                if transfer {
                    estate_accept(policy, &store, &staged).unwrap();
                }
                *store.clock.lock().unwrap() = Some(invalid_now);
                let error = if transfer {
                    estate_transfer(
                        policy,
                        &store,
                        &staged,
                        EstateDestination::Package {
                            directory: destination.clone(),
                        },
                    )
                    .unwrap_err()
                } else {
                    estate_accept(policy, &store, &staged).err().unwrap()
                };
                *store.clock.lock().unwrap() = None;
                assert_eq!(
                    error.downcast_ref::<ListingError>(),
                    Some(&ListingError::StaleGeneration)
                );
                assert!(fs::read_dir(&destination).unwrap().next().is_none());
            }
        }
        let authority = review("private-estate", hash, &inputs).unwrap();
        for change in [
            (|card: &mut crate::estate_pack::DataCard| {
                card.role = crate::estate_pack::AuthorityRole::Trustee
            }) as fn(&mut _),
            |card| card.authority_statement.push('.'),
            |card| {
                card.authority_document_sha256 = crate::estate_pack::hash(b"tampered hash").unwrap()
            },
        ] {
            let staged = stage_fixture(authority.clone(), change);
            assert_eq!(
                estate_load(policy, &store, &staged)
                    .err()
                    .unwrap()
                    .downcast_ref::<ListingError>(),
                Some(&ListingError::StaleGeneration)
            );
        }
    }
    let fresh = review("private-estate", hash, &inputs).unwrap();
    assert!(staged(&fresh.stamp.revision, &inputs).is_ok());
    let sample_target = EstateReleaseTarget {
        surface: EstateSurface::Sample,
        destination_scope: None,
        ..target.clone()
    };
    let omission = EstateReviewDecision {
        target: sample_target.clone(),
        expected_output_sha256: None,
        disposition: EstateDisposition::Omit,
        ..retention
    };
    store
        .record_estate_scan_decision(&omission, &sample_target, &unit, None, None, &runtime)
        .unwrap();
    assert!(staged(&fresh.stamp.revision, &inputs).is_err());
    let updated = review("private-estate", hash, &inputs).unwrap();
    store
        .withdraw_estate_authority(generation, &updated.stamp.revision, &|| Ok(()))
        .unwrap();
    assert!(staged(&updated.stamp.revision, &inputs).is_err());
    assert!(review("private-estate", hash, &inputs).is_err());
    let binding = |target| EstateReadbackContext {
        generation,
        scan_run: run,
        revision: &revision,
        target,
    };
    let saved = store
        .estate_scan_decision(
            binding(&target),
            &finding,
            &unit,
            Some(&unit.value),
            &runtime,
        )
        .unwrap()
        .unwrap();
    let EstateDisposition::Retain {
        actor,
        approved_at: saved_at,
        exact_value,
        destination_scope,
        disclosure_basis,
    } = saved.disposition
    else {
        panic!("Buyer disclosure decision was replaced");
    };
    assert_eq!(actor, "Fixture reviewer");
    assert_eq!(saved_at, approved_at);
    assert_eq!(exact_value, unit.value);
    assert_eq!(destination_scope, "reviewed private ZIP");
    assert_eq!(disclosure_basis, "Fixture consent");
    assert!(matches!(
        store
            .estate_scan_decision(binding(&sample_target), &finding, &unit, None, &runtime)
            .unwrap()
            .unwrap()
            .disposition,
        EstateDisposition::Omit
    ));
    assert!(store
        .estate_scan_decision(
            binding(&target),
            &finding,
            &unit,
            Some("different output"),
            &runtime
        )
        .unwrap()
        .is_none());

    let (authored_run, authored_revision) = store
        .estate_authored_scan_revision(generation, &runtime)
        .unwrap();
    let authored_target = EstateReleaseTarget {
        surface: EstateSurface::Card,
        output_id: Uuid::new_v4(),
        destination_scope: None,
    };
    let authored = estate::Unit {
        location: "card/description".into(),
        value: "author@example.net".into(),
    };
    let authored_finding = estate_scan::Finding {
        location: authored.location.clone(),
        end: authored.value.len(),
        value_sha256: estate_scan::hash(authored.value.as_bytes()),
        ..finding
    };
    let binding = || EstateReadbackContext {
        generation,
        scan_run: authored_run,
        revision: &authored_revision,
        target: &authored_target,
    };
    let evidence = EstateReadbackScans::fixture(
        binding(),
        &authored,
        estate_scan::EstateScanResult {
            revision: authored_revision.clone(),
            findings: vec![authored_finding.clone()],
            peak_rss_bytes: 0,
        },
    );
    let decision = EstateReviewDecision {
        generation,
        scan_run: authored_run,
        revision: authored_revision.clone(),
        target: authored_target.clone(),
        finding: authored_finding.clone(),
        expected_output_sha256: None,
        disposition: EstateDisposition::Omit,
    };
    let edited = estate::Unit {
        location: authored.location.clone(),
        value: format!("{} extra", authored.value),
    };
    assert!(store
        .record_estate_scan_decision(&decision, &authored_target, &authored, None, None, &runtime)
        .is_err());
    assert!(store
        .record_estate_scan_decision(
            &decision,
            &authored_target,
            &edited,
            None,
            Some(&evidence),
            &runtime
        )
        .is_err());
    store
        .record_estate_scan_decision(
            &decision,
            &authored_target,
            &authored,
            None,
            Some(&evidence),
            &runtime,
        )
        .unwrap();
    assert!(matches!(
        store
            .estate_scan_decision(binding(), &authored_finding, &authored, None, &runtime)
            .unwrap()
            .unwrap()
            .disposition,
        EstateDisposition::Omit
    ));
    assert!(store
        .estate_scan_decision(binding(), &authored_finding, &edited, None, &runtime)
        .unwrap()
        .is_none());

    // Review must detect new nested sources before either inventory or scan page is opened.
    store
        .estate_item_scan(generation, item.item_id, &runtime)
        .unwrap();
    fs::write(nested.join("new.txt"), "Added after scan completion").unwrap();
    assert!(matches!(
        store
            .estate_item_scan(generation, item.item_id, &runtime)
            .err()
            .unwrap()
            .downcast_ref::<ListingError>(),
        Some(ListingError::StaleGeneration)
    ));
    assert_eq!(
        store
            .estate_scan_page(generation, None, None, &runtime)
            .unwrap()
            .state,
        "stale"
    );
}

#[cfg(unix)]
#[cfg(test)]
fn frozen_estate_authority_fixture(
    store: &ReviewStore,
    policy: &ListingPolicy,
    inventory_generation: Uuid,
    runtime: &Path,
    candidates: Vec<EstateCandidate>,
    authority: EstateAuthorityReview,
    change: fn(&mut crate::estate_pack::DataCard),
) -> CurrentReview {
    use crate::estate_pack::{
        DataCard, EstateLedger, EstateProfile, SampleCommitment, ScanOutcome, ZIP_NAME,
    };

    let pack_id = Uuid::new_v4();
    let scan_run = candidates[0].scan.run;
    let ledger = EstateLedger {
        pack_id,
        members: vec![],
        sample: None,
        sample_transform_count: 0,
        identity_terms: vec![],
    };
    let mut card = DataCard {
        version: 1,
        description: String::new(),
        source_description: String::new(),
        document_count: 0,
        table_count: 0,
        derived_bytes: 0,
        date_from: None,
        date_until: None,
        formats: BTreeSet::new(),
        scan_outcome: ScanOutcome::NoFindings,
        finding_categories: BTreeSet::new(),
        findings: 0,
        redactions: 0,
        exclusions: 0,
        retentions: 0,
        csv_transform_rule: crate::estate_csv::RULE.into(),
        csv_transform_count: 0,
        role: authority.stamp.role,
        authority_statement: authority.stamp.authority_statement.clone(),
        authority_document_sha256: authority.stamp.authority_document_sha256.clone(),
    };
    change(&mut card);
    let payload = store.work_directory().unwrap();
    let work = store.work_directory().unwrap();
    let mut zip = crate::estate_pack::write_zip(
        tempfile::tempfile_in(work.path()).unwrap(),
        work.path(),
        &card,
        &ledger.index(),
        &|| Ok(()),
    )
    .unwrap();
    let zip = crate::estate_pack::stage_zip(&mut zip, &payload.path().join(ZIP_NAME), &|| Ok(()))
        .unwrap();
    let profile = EstateProfile {
        inventory_generation,
        scan_run,
        projection_version: candidates[0].scan.revision.projection_version,
        authority_revision: authority.stamp.revision.clone(),
        authority_validity: Some(authority.mandate.clone()),
        selection_sha256: digest(
            &candidates
                .iter()
                .map(|candidate| candidate.row.item_id)
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        local_manifest_sha256: digest(&ledger).unwrap(),
        zip: zip.into(),
        card,
        sample: SampleCommitment::None,
    };
    let binding = EstateBinding {
        authority: Some(authority),
        inventory_generation,
        scan_run,
        scanner_resource: runtime.to_owned(),
        items: candidates
            .into_iter()
            .map(|candidate| candidate.binding)
            .collect(),
        destination_scope: None,
    };
    let review = ListingReview {
        schema_version: crate::review::ReviewVersion::V1,
        pack_id,
        estate: Some(profile),
        staged_artifacts: vec![],
        metadata_inventory_schema_version: 1,
        metadata_inventory: vec![],
        projection_inventory: vec![],
        source_revision: String::from(digest(&binding.items).unwrap()),
        index_revision: scan_run.to_string(),
        embedding_recipe_sha256: crate::estate_pack::hash(b"fixture").unwrap(),
        warnings: vec![],
        exclusions: vec![],
        accepted_review_hash: None,
        completed_transfer_fingerprint: None,
    };
    store
        .lock(policy, pack_id)
        .unwrap()
        .freeze_estate(binding, review, payload.path(), &ledger, &|| Ok(()))
        .unwrap()
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "requires the built parser worker"]
fn estate_scan_worker_refusals_are_item_exclusions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let store = ReviewStore::open(&base.join("reviews")).unwrap();
    let source = base.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("fixture.txt"), "fixture@example.com").unwrap();
    let runtime = base.join("runtime");
    fs::create_dir_all(runtime.join("python/bin")).unwrap();
    fs::write(
        runtime.join("models.json"),
        r#"{"en":"sm","de":"sm","fr":"sm","nl":"sm"}"#,
    )
    .unwrap();
    fs::write(
        runtime.join("scan.py"),
        include_bytes!("../../../scripts/estate-presidio/scan.py"),
    )
    .unwrap();
    fs::write(
        runtime.join("recognizers.yml"),
        include_bytes!("../../../scripts/estate-presidio/recognizers.yml"),
    )
    .unwrap();
    // The pinned Python self-test exercises the actual recognizer timeout.
    // Reproduce its exit status at the Rust process boundary without altering
    // the hashed scanner or adding a failure switch to the shipping runtime.
    let interpreter = runtime.join("python/bin/python3.12");
    fs::write(&interpreter, "#!/bin/sh\n/bin/cat >/dev/null\nexit 75\n").unwrap();
    fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o700)).unwrap();
    let worker = PathBuf::from(std::env::var_os("VZ_ESTATE_WORKER").unwrap());
    let locale = ScanLocale::Gb;
    let revision = estate_scan::revision(&runtime, 1, "fixture".into(), locale).unwrap();
    let request = estate_scan::EstateScanJob::new(
        runtime.clone(),
        revision,
        vec![estate::Unit {
            location: "text/1".into(),
            value: "fixture@example.com".into(),
        }],
    )
    .unwrap();
    assert_eq!(
        vz_core::worker::run_estate_scan(&worker, request, || Ok(()))
            .unwrap_err()
            .to_string(),
        "ESTATE_SCAN_INVALID_OUTPUT"
    );
    let generation = Uuid::new_v4();
    let roots = [source];
    store.begin_estate_inventory(generation, &roots).unwrap();
    store
        .run_estate_inventory(generation, &roots, worker.clone(), None, &|| Ok(()))
        .unwrap();
    for (script, reason) in [
        (
            "#!/bin/sh\n/bin/cat >/dev/null\nexit 75\n",
            "Offline scanner did not return a complete valid result",
        ),
        (
            "#!/bin/sh\n/bin/cat >/dev/null\n: > \"${3%/*}/child-ready\"\nexec /bin/sleep 20\n",
            "Offline scanner memory accounting unavailable",
        ),
    ] {
        fs::write(&interpreter, script).unwrap();
        let run = Uuid::new_v4();
        store.begin_estate_scan(generation, run, locale).unwrap();
        store
            .run_estate_scan_with(
                EstateScanRun {
                    generation,
                    run,
                    locale,
                    worker: worker.clone(),
                    runtime: runtime.clone(),
                    pdfium: None,
                },
                &|| Ok(()),
                &|worker, request, check| {
                    vz_core::worker::run_estate_scan_with_group_sample(
                        worker,
                        request,
                        check,
                        |_| (!runtime.join("child-ready").exists()).then_some(1),
                    )
                },
            )
            .unwrap();
        let report = store
            .estate_scan_page(generation, None, None, &runtime)
            .unwrap();
        assert_eq!(report.state, "complete");
        assert_eq!(report.scanned_items, 0);
        assert_eq!(report.exclusions, 1);
        assert_eq!(report.rows[0].reason.as_deref(), Some(reason));
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "requires a hash-locked packed scanner and built parser worker"]
fn estate_scan_authored_omission_survives_all_source_items_excluded() {
    use crate::sanitize::{scan_estate_readback, EstateDisposition};

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let store = ReviewStore::open(&base.join("reviews")).unwrap();
    let source = base.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("fixture.png"), "image requiring OCR").unwrap();
    let roots = [source];
    let runtime = PathBuf::from(std::env::var_os("VZ_ESTATE_RUNTIME").unwrap());
    let worker = PathBuf::from(std::env::var_os("VZ_ESTATE_WORKER").unwrap());
    let generation = Uuid::new_v4();
    let run = Uuid::new_v4();
    let locale = ScanLocale::Gb;
    store.begin_estate_inventory(generation, &roots).unwrap();
    store
        .run_estate_inventory(generation, &roots, worker.clone(), None, &|| Ok(()))
        .unwrap();
    store.begin_estate_scan(generation, run, locale).unwrap();
    store
        .run_estate_scan(
            EstateScanRun {
                generation,
                run,
                locale,
                worker: worker.clone(),
                runtime: runtime.clone(),
                pdfium: None,
            },
            &|| Ok(()),
        )
        .unwrap();
    let report = store
        .estate_scan_page(generation, None, None, &runtime)
        .unwrap();
    assert_eq!(report.state, "complete");
    assert_eq!(report.scanned_items, 0);
    assert_eq!(report.exclusions, 1);
    assert_eq!(
        report.rows[0].reason.as_deref(),
        Some(Status::NeedsOcr.reason())
    );

    let (scan_run, revision) = store
        .estate_authored_scan_revision(generation, &runtime)
        .unwrap();
    assert_eq!(scan_run, run);
    let target = EstateReleaseTarget {
        surface: EstateSurface::Listing,
        output_id: Uuid::new_v4(),
        destination_scope: None,
    };
    let context = || EstateReadbackContext {
        generation,
        scan_run,
        target: &target,
        revision: &revision,
    };
    let unit = || estate::Unit {
        location: "listing/description".into(),
        value: "author@example.net".into(),
    };
    let scans = scan_estate_readback(
        &worker,
        &runtime,
        context(),
        estate::Extraction {
            units: vec![unit()],
            ..Default::default()
        },
        None,
        &|| Ok(()),
    )
    .unwrap();
    let finding = scans
        .delivered()
        .findings
        .iter()
        .find(|finding| finding.entity == estate_scan::Entity::Email)
        .unwrap();
    let decision = EstateReviewDecision {
        generation,
        scan_run,
        revision: revision.clone(),
        target: target.clone(),
        finding: finding.clone(),
        expected_output_sha256: None,
        disposition: EstateDisposition::Omit,
    };
    store
        .record_estate_scan_decision(&decision, &target, &unit(), None, Some(&scans), &runtime)
        .unwrap();
    assert!(matches!(
        store
            .estate_scan_decision(context(), finding, &unit(), None, &runtime)
            .unwrap()
            .unwrap()
            .disposition,
        EstateDisposition::Omit
    ));
}

#[cfg(unix)]
#[test]
fn estate_inventory_rejects_private_and_overlapping_root_aliases() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let source = base.join("Source");
    let files = source.join("Files");
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("item.bin"), "inventory").unwrap();
    let store = ReviewStore::open(&source.join("Reviews")).unwrap();
    fs::create_dir(store.root.join("nested")).unwrap();
    fs::write(store.root.join("nested/secret.txt"), "private").unwrap();

    let alias = base.join("SOURCE");
    let case_insensitive = alias.is_dir();
    let scan_root = if case_insensitive { &alias } else { &source };
    let private = if case_insensitive {
        alias.join("REVIEWS")
    } else {
        store.root.clone()
    };
    for rejected in [private.clone(), private.join("nested")] {
        let generation = Uuid::new_v4();
        let error = store
            .begin_estate_inventory(generation, &[rejected])
            .unwrap_err();
        assert!(error.to_string().contains("outside private review storage"));
        assert!(!store.estate_directory(generation).exists());
    }

    let generation = Uuid::new_v4();
    let duplicate = if case_insensitive {
        alias.join("FILES")
    } else {
        files.clone()
    };
    for overlapping in [
        vec![files, duplicate.clone()],
        vec![source.clone(), duplicate],
    ] {
        let error = store
            .begin_estate_inventory(generation, &overlapping)
            .unwrap_err();
        assert!(error.to_string().contains("overlapping scopes"));
        assert!(!store.estate_directory(generation).exists());
    }

    let roots = [scan_root.clone()];
    store.begin_estate_inventory(generation, &roots).unwrap();
    store
        .run_estate_inventory(generation, &roots, PathBuf::new(), None, &|| Ok(()))
        .unwrap();
    let page = store
        .estate_inventory_page(generation, None, EstateFilters::default(), false)
        .unwrap();
    assert_eq!(page.roots[0].state, Completeness::Complete);
    assert_eq!(
        (page.totals.physical_files, page.totals.physical_bytes),
        (1, 9)
    );
    let mut paths: Vec<_> = page
        .rows
        .iter()
        .map(|entry| entry.row.relative_path.as_deref().unwrap())
        .collect();
    paths.sort_unstable();
    assert_eq!(paths, ["", "Files", "Files/item.bin", "Reviews"]);
    assert_eq!(
        page.rows
            .iter()
            .filter(|row| row.row.status == Status::PrivateStorage)
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn estate_inventory_attachment_write_error_fences_the_root() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let store = ReviewStore::open(&base.join("reviews")).unwrap();
    let root = base.join("source");
    fs::create_dir(&root).unwrap();
    let roots = [root];
    let message = b"Subject: Estate fixture\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nMessage body\r\n--x\r\nContent-Type: text/plain; name=attachment.txt\r\nContent-Disposition: attachment\r\n\r\nAttachment body\r\n--x--\r\n";

    for format in ["eml", "mbox"] {
        let path = roots[0].join(format!("message.{format}"));
        let mut bytes = Vec::new();
        if format == "mbox" {
            bytes.extend_from_slice(b"From sender Thu Jan  1 00:00:00 1970\n");
        }
        bytes.extend_from_slice(message);
        fs::write(&path, bytes).unwrap();

        let generation = Uuid::new_v4();
        store.begin_estate_inventory(generation, &roots).unwrap();
        let db = store.open_estate_database(generation).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_attachment BEFORE INSERT ON inventory_rows
             WHEN NEW.kind = 'attachment' AND NEW.format = 'txt'
             BEGIN SELECT RAISE(ABORT, 'fixture attachment write failed'); END;",
        )
        .unwrap();
        let projector =
            estate::Projector::new(PathBuf::new(), None, base.clone()).with_inline_worker();
        let error = store
            .scan_estate_inventory(&db, generation, &roots, &projector, &|| Ok(()))
            .unwrap_err();
        assert!(error
            .downcast_ref::<rusqlite::Error>()
            .unwrap()
            .to_string()
            .contains("fixture attachment write failed"));

        // Inspect the state left by the scan before page loading can recover it.
        let page = store
            .estate_inventory_page(generation, None, EstateFilters::default(), true)
            .unwrap();
        assert_eq!(page.roots[0].state, Completeness::Incomplete);
        assert_eq!(page.roots[0].walk, Completeness::Incomplete);
        assert_eq!(page.roots[0].reason, Some(Status::Interrupted));
        assert_eq!((page.totals.messages, page.totals.attachments), (1, 0));
        let error = store
            .begin_estate_scan(generation, Uuid::new_v4(), ScanLocale::Gb)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ListingError>(),
            Some(&ListingError::StaleGeneration)
        );
        let row = &page
            .rows
            .iter()
            .find(|entry| entry.row.kind == estate::Kind::Message)
            .unwrap()
            .row;
        assert_eq!(row.status, Status::Extracted);
        let error = store
            .estate_item_projection(
                generation,
                row.item_id,
                row.source_revision.as_deref().unwrap(),
                PathBuf::new(),
                None,
                &|| Ok(()),
            )
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ListingError>(),
            Some(&ListingError::StaleGeneration)
        );
        fs::remove_file(path).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn estate_inventory_keeps_mail_staging_failure_item_level() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let store = ReviewStore::open(&base.join("reviews")).unwrap();
    let root = base.join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("message.eml"), "Subject: Fixture\n\nText").unwrap();
    fs::write(root.join("eligible.png"), "Image coverage").unwrap();
    let scratch = base.join("scratch");
    fs::write(&scratch, "Not a directory").unwrap();

    let roots = [root];
    let generation = Uuid::new_v4();
    store.begin_estate_inventory(generation, &roots).unwrap();
    let db = store.open_estate_database(generation).unwrap();
    let projector = estate::Projector::new(PathBuf::new(), None, scratch).with_inline_worker();
    store
        .scan_estate_inventory(&db, generation, &roots, &projector, &|| Ok(()))
        .unwrap();

    let page = store
        .estate_inventory_page(generation, None, EstateFilters::default(), false)
        .unwrap();
    let message = &page
        .rows
        .iter()
        .find(|entry| entry.row.kind == estate::Kind::Message)
        .unwrap()
        .row;
    assert_eq!(message.status, Status::WorkerFailed);
    assert_eq!(message.reason, Status::WorkerFailed.reason());
    assert_eq!(page.roots[0].state, Completeness::Complete);
    assert_eq!(page.roots[0].walk, Completeness::Complete);
    assert_eq!(page.roots[0].reason, None);

    let png = &page
        .rows
        .iter()
        .find(|entry| entry.row.relative_path.as_deref() == Some("eligible.png"))
        .unwrap()
        .row;
    let result = store
        .estate_item_projection(
            generation,
            png.item_id,
            png.source_revision.as_deref().unwrap(),
            PathBuf::new(),
            None,
            &|| Ok(()),
        )
        .unwrap();
    assert_eq!(result.status, Status::NeedsOcr);
}

#[cfg(unix)]
#[test]
fn estate_inventory_fences_wholly_failed_worker_run() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let store = ReviewStore::open(&base.join("reviews")).unwrap();
    let root = base.join("source");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("document.txt"), "Text").unwrap();
    fs::write(root.join("message.eml"), "Subject: Fixture\n\nText").unwrap();
    fs::write(root.join("eligible.png"), "Image coverage").unwrap();
    let roots = [root];
    let generation = Uuid::new_v4();
    store.begin_estate_inventory(generation, &roots).unwrap();
    store
        .run_estate_inventory(
            generation,
            &roots,
            base.join("missing-worker"),
            None,
            &|| Ok(()),
        )
        .unwrap();

    let page = store
        .estate_inventory_page(generation, None, EstateFilters::default(), false)
        .unwrap();
    assert_eq!(page.roots[0].state, Completeness::Incomplete);
    assert_eq!(page.roots[0].walk, Completeness::Complete);
    assert_eq!(page.roots[0].reason, Some(Status::WorkerFailed));
    let error = store
        .begin_estate_scan(generation, Uuid::new_v4(), ScanLocale::Gb)
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ListingError>(),
        Some(&ListingError::StaleGeneration)
    );
    for kind in [estate::Kind::PhysicalFile, estate::Kind::Message] {
        assert!(page.rows.iter().any(|entry| {
            entry.row.kind == kind
                && entry.row.status == Status::WorkerFailed
                && entry.row.reason == Status::WorkerFailed.reason()
        }));
    }
    let row = &page
        .rows
        .iter()
        .find(|entry| entry.row.status == Status::NeedsOcr)
        .unwrap()
        .row;
    let error = store
        .estate_item_projection(
            generation,
            row.item_id,
            row.source_revision.as_deref().unwrap(),
            PathBuf::new(),
            None,
            &|| Ok(()),
        )
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ListingError>(),
        Some(&ListingError::StaleGeneration)
    );
}

#[cfg(unix)]
#[test]
fn estate_inventory_fences_lost_traversal_and_disconnected_roots() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let store = ReviewStore::open(&base.join("reviews")).unwrap();
    let archive_root = base.join("archive");
    let walk_root = base.join("walk");
    let clean_root = base.join("clean");
    let disconnected = base.join("disconnected");
    let subtree = walk_root.join("unreadable");
    fs::create_dir_all(&subtree).unwrap();
    for root in [&archive_root, &clean_root] {
        fs::create_dir(root).unwrap();
    }
    for root in [&archive_root, &walk_root, &clean_root] {
        fs::write(
            root.join("eligible.png"),
            "C1 records image coverage for C5",
        )
        .unwrap();
    }
    let unreadable_file = clean_root.join("unreadable.bin");
    fs::write(&unreadable_file, "Unreadable item").unwrap();
    fs::set_permissions(&unreadable_file, fs::Permissions::from_mode(0o000)).unwrap();
    let file_unreadable = File::open(&unreadable_file).is_err();
    fs::write(
        archive_root.join("interrupted.mbox"),
        b"Subject: Unproven boundary\n\nBody",
    )
    .unwrap();
    fs::set_permissions(&subtree, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = fs::read_dir(&subtree).is_err();
    let roots = [archive_root, walk_root, clean_root, disconnected];
    let generation = Uuid::new_v4();
    store.begin_estate_inventory(generation, &roots).unwrap();
    let result = store.run_estate_inventory(generation, &roots, PathBuf::new(), None, &|| Ok(()));
    result.unwrap();

    let page = store
        .estate_inventory_page(generation, None, EstateFilters::default(), false)
        .unwrap();
    fs::set_permissions(&subtree, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(page.roots[0].walk, Completeness::Complete);
    assert_eq!(page.roots[0].reason, Some(Status::Interrupted));
    assert_eq!(page.roots[2].state, Completeness::Complete);
    assert_eq!(page.roots[3].reason, Some(Status::RootUnavailable));
    assert_eq!(page.roots[3].walk, Completeness::Incomplete);
    if file_unreadable {
        assert!(page
            .rows
            .iter()
            .any(|entry| entry.row.status == Status::Unreadable
                && entry.row.relative_path.as_deref() == Some("unreadable.bin")));
    }
    if unreadable {
        assert_eq!(page.roots[1].reason, Some(Status::Unreadable));
        assert_eq!(page.roots[1].walk, Completeness::Incomplete);
    }

    for entry in page
        .rows
        .iter()
        .filter(|entry| entry.row.status == Status::NeedsOcr)
    {
        let row = &entry.row;
        let result = store.estate_item_projection(
            generation,
            row.item_id,
            row.source_revision.as_deref().unwrap(),
            PathBuf::new(),
            None,
            &|| Ok(()),
        );
        if row.root_id == 1 || (row.root_id == 2 && unreadable) {
            assert_eq!(
                result.unwrap_err().downcast_ref::<ListingError>(),
                Some(&ListingError::StaleGeneration)
            );
        } else {
            assert_eq!(result.unwrap().status, Status::NeedsOcr);
        }
    }
}

use crate::estate_authority::{
    self, AuthorityEvidence, EstateAuthorityReview, EstateAuthorityScope, EstateCustodyEntry,
    EstateMandateV1, EstateReviewInputs, EstateScopeEntry, EstateScopeKind, LocalAuthority,
};

const ESTATE_AUTHORITY_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS estate_authority_v1 (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), estate_id TEXT NOT NULL,
        key BLOB NOT NULL, record TEXT, invalidated INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE IF NOT EXISTS estate_authority_scope_v1 (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), reference TEXT NOT NULL,
        commitment TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS estate_authority_history_v1 (
        revision TEXT PRIMARY KEY, record TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS estate_authority_current_v1 (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        revision TEXT NOT NULL REFERENCES estate_authority_history_v1(revision)
    );
    CREATE TABLE IF NOT EXISTS estate_acceptance_v1 (
        pack TEXT NOT NULL, generation TEXT NOT NULL, PRIMARY KEY(pack,generation)
    );";

impl ReviewStore {
    fn estate_document_hash(path: &Path, check: &dyn Fn() -> Result<()>) -> Result<Sha256> {
        ensure!(
            path.is_absolute(),
            "Choose an absolute local authority document path"
        );
        let parent = path
            .parent()
            .context("Authority document needs a parent directory")?;
        plain_directory(parent)?;
        let hash = hash_file_checked(path, check)
            .context("Could not verify the local authority document")?;
        plain_directory(parent)?;
        ensure!(hash.size > 0, "The authority document is empty");
        Ok(hash.sha256)
    }

    fn check_private_estate_files(
        &self,
        db: &Connection,
        mandate: &EstateMandateV1,
        ids: &BTreeSet<i64>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        const OVERLAP: &str =
            "Private authority or evidence file overlaps the selected package or sample";
        let document = fs::canonicalize(&mandate.document_ref)?;
        let mut hashes = BTreeMap::from([(
            check_regular(&document)?.len(),
            BTreeSet::from([mandate.document_sha256.as_str().to_owned()]),
        )]);
        let mut paths = BTreeSet::from([document]);
        for path in &mandate.evidence_refs {
            let path = fs::canonicalize(path).context("Could not verify local estate evidence")?;
            let hash = hash_file_checked(&path, check)?;
            hashes
                .entry(hash.size)
                .or_default()
                .insert(String::from(hash.sha256));
            paths.insert(path);
        }
        let mut sources = BTreeSet::new();
        for id in ids {
            check()?;
            let (root, physical) =
                Self::estate_physical_source(db, *id)?.ok_or(ListingError::StaleGeneration)?;
            let source = fs::canonicalize(estate::physical_source_path(&root, &physical)?)?;
            if !sources.contains(&source) {
                ensure!(!paths.contains(&source), "{OVERLAP}");
                if let Some(hashes) = hashes.get(&fs::metadata(&source)?.len()) {
                    ensure!(
                        !hashes.contains(hash_file_checked(&source, check)?.sha256.as_str()),
                        "{OVERLAP}"
                    );
                }
                sources.insert(source);
            }
            if physical.item_id != *id {
                let child: Row = db.query_row(
                    "SELECT payload FROM inventory_rows WHERE item_id=?1",
                    [id],
                    |r| serde_json::from_str(&r.get::<_, String>(0)?).map_err(estate_conversion),
                )?;
                let (size, digest) = estate::decoded_child_digest(
                    &root,
                    &physical,
                    &child,
                    Some(&self.root),
                    check,
                )?;
                ensure!(
                    !hashes
                        .get(&size)
                        .is_some_and(|hashes| hashes.contains(&digest)),
                    "{OVERLAP}"
                );
            }
        }
        Ok(())
    }

    fn estate_scope(db: &Connection, ids: &BTreeSet<i64>) -> Result<BTreeSet<EstateScopeEntry>> {
        let mut scope = BTreeSet::new();
        let mut ancestry = db.prepare(
            "WITH RECURSIVE ancestry(id,parent,root,kind,revision) AS (
                SELECT item_id,parent_id,root_id,kind,json_extract(payload,'$.source_revision')
                FROM inventory_rows WHERE item_id=?1
                UNION
                SELECT i.item_id,i.parent_id,i.root_id,i.kind,json_extract(i.payload,'$.source_revision')
                FROM inventory_rows i JOIN ancestry a ON i.item_id=a.parent
                WHERE a.kind IN ('message','attachment')
             )
             SELECT id,kind,revision FROM ancestry
             UNION SELECT r.root_id,'source',r.revision FROM inventory_roots r
             WHERE r.root_id=(SELECT root_id FROM inventory_rows WHERE item_id=?1)",
        )?;
        for id in ids {
            let entries = ancestry
                .query_map([id], |r| {
                    let kind = match r.get::<_, String>(1)?.as_str() {
                        "source" => EstateScopeKind::Source,
                        "physical_file" => EstateScopeKind::Item,
                        _ => EstateScopeKind::Child,
                    };
                    Ok(EstateScopeEntry {
                        kind,
                        id: r.get(0)?,
                        revision: r.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ensure!(
                entries.iter().any(|e| e.kind == EstateScopeKind::Item),
                ListingError::StaleGeneration
            );
            scope.extend(entries);
        }
        Ok(scope)
    }

    pub(crate) fn estate_authority_scope(
        &self,
        generation: Uuid,
        ids: &BTreeSet<i64>,
        document: &Path,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<EstateAuthorityScope> {
        ensure!(
            !ids.is_empty() && ids.len() <= crate::estate_pack::MAX_ITEMS,
            "Choose eligible inventory items"
        );
        let db = self.open_estate_database(generation)?;
        self.refresh_estate_roots(&db)?;
        Self::check_estate_scope_complete(&db)?;
        for &id in ids {
            check()?;
            self.check_estate_scan_source(&db, id)?;
        }
        let scope = Self::estate_scope(&db, ids)?;
        let document_sha256 = Self::estate_document_hash(document, check)?;
        let scope_ref = Uuid::new_v4();
        let commitment = digest(&(ids, &scope, document, &document_sha256))?;
        check()?;
        db.execute_batch(ESTATE_AUTHORITY_SCHEMA)?;
        db.execute(
            "INSERT INTO estate_authority_scope_v1 VALUES (1,?1,?2)
             ON CONFLICT(singleton) DO UPDATE SET reference=excluded.reference,
               commitment=excluded.commitment",
            params![scope_ref.to_string(), commitment.as_str()],
        )?;
        Ok(EstateAuthorityScope {
            scope_ref,
            source_count: scope
                .iter()
                .filter(|e| e.kind == EstateScopeKind::Source)
                .count(),
            item_count: scope
                .iter()
                .filter(|e| e.kind == EstateScopeKind::Item)
                .count(),
            child_count: scope
                .iter()
                .filter(|e| e.kind == EstateScopeKind::Child)
                .count(),
            document_sha256,
        })
    }

    fn authority_scan(candidates: &[EstateCandidate]) -> Result<Sha256> {
        digest(
            &candidates
                .iter()
                .map(|item| (item.scan.run, &item.binding))
                .collect::<Vec<_>>(),
        )
    }

    fn read_estate_authority(db: &Connection, active: bool) -> Result<LocalAuthority> {
        let record: Option<String> = db
            .query_row(
                "SELECT COALESCE(h.record, a.record) FROM estate_authority_v1 a
             LEFT JOIN estate_authority_current_v1 c USING(singleton)
             LEFT JOIN estate_authority_history_v1 h USING(revision)
             WHERE a.singleton=1 AND (?1=0 OR a.invalidated=0)",
                [active],
                |r| r.get(0),
            )
            .optional()
            .context(ListingError::StaleGeneration)?
            .flatten();
        Ok(serde_json::from_str(
            &record.ok_or(ListingError::StaleGeneration)?,
        )?)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn review_estate_authority(
        &self,
        generation: Uuid,
        mandate: EstateMandateV1<Uuid>,
        custody: Vec<EstateCustodyEntry<usize>>,
        inputs: &EstateReviewInputs,
        runtime: &Path,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<EstateAuthorityReview> {
        estate_authority::check_selection(inputs)?;
        let ids = &inputs.selection.item_ids;
        let candidates = self.estate_candidates(generation, ids, runtime, check)?;
        // C2 is the authority for exact per-finding disclosure decisions. Bind
        // their reviewed bytes through the candidate digest without returning them.
        for decision in candidates.iter().flat_map(|candidate| &candidate.decisions) {
            if let crate::sanitize::EstateDisposition::Retain {
                actor,
                approved_at,
                exact_value,
                destination_scope,
                disclosure_basis,
            } = &decision.disposition
            {
                ensure!(
                    decision.target.surface == EstateSurface::DerivedPackage
                        && inputs.selection.destination_scope.as_deref() == Some(destination_scope.as_str())
                        && decision.target.destination_scope.as_deref() == Some(destination_scope.as_str())
                        && !destination_scope.trim().is_empty()
                        && !actor.trim().is_empty()
                        && *approved_at <= chrono::Utc::now()
                        && !disclosure_basis.trim().is_empty()
                        && !exact_value.is_empty()
                        && estate_scan::hash(exact_value.as_bytes()) == decision.finding.value_sha256
                        && decision.expected_output_sha256.is_some(),
                    "Review the exact retained data and disclosure basis for this package destination"
                );
            }
        }
        let mut db = self.open_estate_database(generation)?;
        let scope = Self::estate_scope(&db, ids)?;
        let scope_ref = mandate.scope;
        let scope_commitment =
            digest(&(ids, &scope, &mandate.document_ref, &mandate.document_sha256))?;
        let sources: Vec<_> = scope
            .iter()
            .filter(|entry| entry.kind == EstateScopeKind::Source)
            .cloned()
            .collect();
        let custody = custody
            .into_iter()
            .map(|entry| {
                let source = sources
                    .get(entry.source)
                    .context("Unknown custody source in the reviewed scope")?;
                Ok(entry.resolve(source.clone()))
            })
            .collect::<Result<Vec<_>>>()?;
        let mandate = mandate.resolve(scope);
        let now = chrono::DateTime::from_timestamp(self.estate_now().timestamp(), 0)
            .context("Invalid UTC clock")?;
        mandate.validate(&mandate.scope, &custody, now)?;
        ensure!(
            mandate.document_sha256 == Self::estate_document_hash(&mandate.document_ref, check)?,
            "The reviewed authority document hash has changed"
        );
        self.check_mandate_scope(&db, &mandate, check)?;
        self.check_private_estate_files(&db, &mandate, ids, check)?;
        let withdrawal = self.estate_withdrawal_path(&mandate)?;
        let evidence = AuthorityEvidence {
            mandate,
            custody,
            confirmed_at: now,
            inputs: digest(inputs)?,
            scan: Self::authority_scan(&candidates)?,
            selected: ids.clone(),
        };
        db.execute_batch(ESTATE_AUTHORITY_SCHEMA)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let reference: Option<String> = tx
            .query_row(
                "SELECT commitment FROM estate_authority_scope_v1 WHERE reference=?1",
                [scope_ref.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(
            reference.as_deref() == Some(scope_commitment.as_str()),
            ListingError::StaleGeneration
        );
        let current_candidates = ids
            .iter()
            .map(|&id| Self::read_estate_candidate(&tx, generation, id, runtime))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            Self::authority_scan(&current_candidates)? == evidence.scan,
            ListingError::StaleGeneration
        );
        let mut key = [0; 32];
        key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        tx.execute(
            "INSERT OR IGNORE INTO estate_authority_v1(singleton,estate_id,key) VALUES (1,?1,?2)",
            params![evidence.mandate.estate_id, key.as_slice()],
        )?;
        let (estate_id, key, legacy): (String, Vec<u8>, Option<String>) = tx.query_row(
            "SELECT estate_id,key,record FROM estate_authority_v1 WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if estate_id != evidence.mandate.estate_id {
            let accepted = self.estate_has_acceptance(&tx)?
                || (legacy.is_some() && self.estate_has_legacy_acceptance(generation)?);
            ensure!(
                !accepted,
                "The inventory is already bound to another estate"
            );
        }
        if let Some(legacy) = legacy {
            let previous: LocalAuthority = serde_json::from_str(&legacy)?;
            tx.execute(
                "INSERT OR IGNORE INTO estate_authority_history_v1 VALUES (?1,?2)",
                params![previous.review.stamp.revision.as_str(), legacy],
            )?;
        }
        ensure!(
            !withdrawal.try_exists()?,
            "The estate mandate was withdrawn"
        );
        let review = estate_authority::commit(&key, generation, &evidence, Uuid::new_v4())?;
        let record = LocalAuthority {
            review: review.clone(),
            evidence,
        };
        tx.execute(
            "INSERT INTO estate_authority_history_v1 VALUES (?1,?2)",
            params![
                review.stamp.revision.as_str(),
                serde_json::to_string(&record)?
            ],
        )?;
        tx.execute(
            "INSERT INTO estate_authority_current_v1 VALUES (1,?1)
             ON CONFLICT(singleton) DO UPDATE SET revision=excluded.revision",
            [review.stamp.revision.as_str()],
        )?;
        tx.execute(
            "UPDATE estate_authority_v1 SET estate_id=?1,invalidated=0 WHERE singleton=1",
            [&record.evidence.mandate.estate_id],
        )?;
        check()?;
        tx.commit()?;
        Ok(review)
    }

    fn estate_has_acceptance(&self, db: &Connection) -> Result<bool> {
        let mut rows = db.prepare("SELECT pack,generation FROM estate_acceptance_v1")?;
        let mut rows = rows.query([])?;
        while let Some(row) = rows.next()? {
            let pack: String = row.get(0)?;
            let generation: String = row.get(1)?;
            if self
                .root
                .join(pack)
                .join(generation)
                .join("accepted.json")
                .try_exists()?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn estate_has_legacy_acceptance(&self, inventory_generation: Uuid) -> Result<bool> {
        // The original preview wrote the receipt directly to the pack, with no
        // inventory-side index. Consult those receipts before rebinding it.
        for pack in fs::read_dir(&self.root)? {
            let pack = pack?;
            if pack.file_name().to_string_lossy().parse::<Uuid>().is_err()
                || !pack.file_type()?.is_dir()
            {
                continue;
            }
            for generation in fs::read_dir(pack.path())? {
                let generation = generation?;
                let path = generation.path();
                if generation
                    .file_name()
                    .to_string_lossy()
                    .parse::<Uuid>()
                    .is_err()
                    || !generation.file_type()?.is_dir()
                    || !path.join("accepted.json").try_exists()?
                {
                    continue;
                }
                let pack: Generation = read_json(&path.join("generation.json"))?;
                if matches!(pack.binding, GenerationBinding::Estate(binding)
                    if binding.inventory_generation == inventory_generation)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn withdraw_estate_authority(
        &self,
        generation: Uuid,
        revision: &Sha256,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let mut db = self.open_estate_database(generation)?;
        db.execute_batch(ESTATE_AUTHORITY_SCHEMA)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let record = Self::read_estate_authority(&tx, false)?;
        ensure!(
            &record.review.stamp.revision == revision,
            ListingError::StaleGeneration
        );
        let marker = self.estate_withdrawal_path(&record.evidence.mandate)?;
        let parent = marker.parent().context("Missing withdrawal directory")?;
        check()?;
        private_directory(parent)?;
        match private_file(&marker) {
            Ok(mut file) => {
                writeln!(file, "{}", chrono::Utc::now().to_rfc3339())?;
                file.sync_all()?;
                sync_directory(parent)?;
                sync_directory(&self.root)?;
            }
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists) => {}
            Err(error) => return Err(error),
        }
        tx.execute(
            "UPDATE estate_authority_v1 SET invalidated=1 WHERE singleton=1",
            [],
        )?;
        check()?;
        tx.commit()?;
        Ok(())
    }

    fn estate_withdrawal_path(&self, mandate: &EstateMandateV1) -> Result<PathBuf> {
        Ok(self
            .root
            .join("estate-withdrawals-v1")
            .join(mandate.withdrawal_id()?.as_str()))
    }

    fn check_mandate_scope(
        &self,
        db: &Connection,
        mandate: &EstateMandateV1,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let ids = mandate
            .scope
            .iter()
            .filter(|e| e.kind != EstateScopeKind::Source)
            .map(|e| e.id)
            .collect();
        ensure!(
            mandate.scope == Self::estate_scope(db, &ids)?,
            "The mandate contains an unknown inventory revision"
        );
        for entry in mandate
            .scope
            .iter()
            .filter(|e| e.kind == EstateScopeKind::Item)
        {
            check()?;
            self.check_estate_scan_source(db, entry.id)?;
        }
        Ok(())
    }

    fn current_estate_authority(
        &self,
        db: &Connection,
        expected: &Sha256,
        now: &dyn Fn() -> chrono::DateTime<chrono::Utc>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<LocalAuthority> {
        db.execute_batch(ESTATE_AUTHORITY_SCHEMA)?;
        let record = Self::read_estate_authority(db, true)?;
        let evidence = &record.evidence;
        let mandate = &evidence.mandate;
        ensure!(
            &record.review.stamp.revision == expected,
            ListingError::StaleGeneration
        );
        let current = Self::estate_document_hash(&mandate.document_ref, check)
            .ok()
            .as_ref()
            == Some(&mandate.document_sha256)
            && !self.estate_withdrawal_path(mandate)?.try_exists()?
            && mandate.check_time(evidence.confirmed_at, now()).is_ok();
        check()?;
        if !current {
            // Compare the exact record to avoid marking a concurrent review stale.
            db.execute(
                "UPDATE estate_authority_v1 SET invalidated=1
                WHERE singleton=1 AND COALESCE(
                    (SELECT revision FROM estate_authority_current_v1 WHERE singleton=1),
                    json_extract(record,'$.review.stamp.revision')
                )=?1",
                [expected.as_str()],
            )?;
            return Err(ListingError::StaleGeneration.into());
        }
        self.check_mandate_scope(db, mandate, check)?;
        self.check_private_estate_files(db, mandate, &evidence.selected, check)?;
        // A withdrawal or replacement can race with the filesystem checks.
        let latest = Self::read_estate_authority(db, true)?;
        ensure!(
            latest.review == record.review
                && !self.estate_withdrawal_path(mandate)?.try_exists()?,
            ListingError::StaleGeneration
        );
        check()?;
        mandate
            .check_time(evidence.confirmed_at, now())
            .context(ListingError::StaleGeneration)?;
        Ok(record)
    }

    pub(crate) fn estate_authority_for_stage(
        &self,
        generation: Uuid,
        revision: &Sha256,
        inputs: &EstateReviewInputs,
        candidates: &[EstateCandidate],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<LocalAuthority> {
        let db = self.open_estate_database(generation)?;
        let record = self.current_estate_authority(&db, revision, &|| self.estate_now(), check)?;
        ensure!(
            record.evidence.inputs == digest(inputs)?
                && record.evidence.scan == Self::authority_scan(candidates)?,
            ListingError::StaleGeneration
        );
        Ok(record)
    }
}

pub(crate) struct EstateCandidate {
    pub row: Row,
    pub source: PathBuf,
    pub scan: EstateItemScan,
    pub binding: EstateItemBinding,
    pub decisions: Vec<crate::sanitize::EstateReviewDecision>,
}

impl ReviewStore {
    pub(crate) fn estate_candidates(
        &self,
        generation: Uuid,
        ids: &BTreeSet<i64>,
        runtime: &Path,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<EstateCandidate>> {
        let db = self.open_estate_database(generation)?;
        self.refresh_estate_roots(&db)?;
        Self::check_estate_scope_complete(&db)?;
        let mut candidates = Vec::with_capacity(ids.len());
        for &id in ids {
            check()?;
            let candidate = (|| {
                self.check_estate_scan_source(&db, id)?;
                Self::load_estate_candidate(&db, generation, id, runtime)
            })()
            .with_context(|| crate::estate_pack::EstateItemReviewError(id))?;
            candidates.push(candidate);
        }
        Ok(candidates)
    }

    fn load_estate_candidate(
        db: &Connection,
        generation: Uuid,
        id: i64,
        runtime: &Path,
    ) -> Result<EstateCandidate> {
        let tx = db.unchecked_transaction()?;
        Self::read_estate_candidate(&tx, generation, id, runtime)
    }

    fn read_estate_candidate(
        tx: &Connection,
        generation: Uuid,
        id: i64,
        runtime: &Path,
    ) -> Result<EstateCandidate> {
        let (run, revision) = Self::current_estate_scan(tx, generation, id, runtime)?;
        let (root, physical) =
            Self::estate_physical_source(tx, id)?.ok_or(ListingError::StaleGeneration)?;
        let row: Row = tx.query_row(
            "SELECT payload FROM inventory_rows WHERE item_id=?1",
            [id],
            |r| serde_json::from_str::<Row>(&r.get::<_, String>(0)?).map_err(estate_conversion),
        )?;
        let fenced: bool = tx.query_row(
            "WITH RECURSIVE ancestors(item_id,parent_id) AS (
                SELECT item_id,parent_id FROM inventory_rows WHERE item_id=?1
                UNION
                SELECT r.item_id,r.parent_id FROM inventory_rows r JOIN ancestors a ON r.item_id=a.parent_id
             )
             SELECT EXISTS(SELECT 1 FROM ancestors a JOIN inventory_traversals t
               ON a.item_id=t.item_id WHERE t.walk!='complete')
             OR EXISTS(SELECT 1 FROM estate_scan_report_v1 WHERE item_id=?1 AND reason IS NOT NULL)",
            [id],
            |r| r.get(0),
        )?;
        ensure!(
            !fenced
                && row.status == Status::Extracted
                && row.source_revision.as_deref() == Some(revision.source_revision.as_str()),
            ListingError::StaleGeneration
        );
        let findings = tx.prepare(
            "SELECT finding FROM estate_scan_report_v1 WHERE item_id=?1 AND finding IS NOT NULL ORDER BY id",
        )?.query_map([id], |r| {
            serde_json::from_str::<estate_scan::Finding>(&r.get::<_, String>(0)?).map_err(estate_conversion)
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        let decisions = tx
            .prepare(
                "SELECT decision FROM estate_scan_decisions_v2 WHERE item_id=?1 ORDER BY finding,target,source_sha256,output_sha256",
            )?
            .query_map([id], |r| {
                serde_json::from_str::<crate::sanitize::EstateReviewDecision>(
                    &r.get::<_, String>(0)?,
                )
                .map_err(estate_conversion)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let binding = EstateItemBinding {
            revision: revision.clone(),
            item_review_sha256: digest(&(&row, &findings, &decisions))?,
        };
        Ok(EstateCandidate {
            source: root.join(
                physical
                    .relative_path
                    .context("Inventory source path is unavailable")?,
            ),
            row,
            scan: EstateItemScan {
                run,
                revision,
                findings,
            },
            binding,
            decisions,
        })
    }

    fn check_estate_binding(
        &self,
        binding: &EstateBinding,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let db = self.open_estate_database(binding.inventory_generation)?;
        self.refresh_estate_roots(&db)?;
        Self::check_estate_scope_complete(&db)?;
        let authority = binding
            .authority
            .as_ref()
            .ok_or(ListingError::StaleGeneration)?;
        for expected in &binding.items {
            check()?;
            let id = expected.revision.item_id;
            self.check_estate_scan_source(&db, id)?;
            let candidate = Self::load_estate_candidate(
                &db,
                binding.inventory_generation,
                id,
                &binding.scanner_resource,
            )?;
            ensure!(
                candidate.scan.run == binding.scan_run && candidate.binding == *expected,
                ListingError::StaleGeneration
            );
        }
        self.current_estate_authority(
            &db,
            &authority.stamp.revision,
            &|| self.estate_now(),
            check,
        )?;
        Ok(())
    }

    pub(crate) fn work_directory(&self) -> Result<tempfile::TempDir> {
        Ok(tempfile::tempdir_in(&self.root)?)
    }
}

impl PackReview<'_> {
    fn write_estate_acceptance(
        &self,
        current: &CurrentReview,
        binding: &EstateBinding,
        receipt: &Path,
    ) -> Result<()> {
        let expected = binding
            .authority
            .as_ref()
            .ok_or(ListingError::StaleGeneration)?;
        let mut db = self
            .store
            .open_estate_database(binding.inventory_generation)?;
        // Record where to find the receipt before writing it. A failed write does
        // not bind the estate ID, and a crash after the write preserves acceptance.
        db.execute(
            "INSERT OR IGNORE INTO estate_acceptance_v1 VALUES (?1,?2)",
            params![current.pack_id.to_string(), current.generation.to_string()],
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let record = ReviewStore::read_estate_authority(&tx, true)?;
        ensure!(
            record.review == *expected
                && !self
                    .store
                    .estate_withdrawal_path(&record.evidence.mandate)?
                    .try_exists()?,
            ListingError::StaleGeneration
        );
        record
            .evidence
            .mandate
            .check_time(record.evidence.confirmed_at, self.store.estate_now())
            .context(ListingError::StaleGeneration)?;
        self.check_policy()?;
        if !receipt.try_exists()? {
            write_json(receipt, &current.review_hash)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn freeze_estate(
        &self,
        binding: EstateBinding,
        review: ListingReview,
        payload: &Path,
        ledger: &crate::estate_pack::EstateLedger,
        progress: &dyn Fn() -> Result<()>,
    ) -> Result<CurrentReview> {
        crate::listing_commands::require_estate(self.policy)?;
        self.freeze_inner(
            GenerationBinding::Estate(binding),
            review,
            payload,
            Some(serde_json::to_value(ledger)?),
            progress,
        )
    }

    pub(crate) fn estate_payload(
        &self,
        current: &CurrentReview,
        accepted: bool,
    ) -> Result<(
        ListingReview,
        PathBuf,
        crate::estate_pack::EstateLedger,
        Option<String>,
    )> {
        crate::listing_commands::require_estate(self.policy)?;
        let generation = self.validate(current, accepted)?;
        let GenerationBinding::Estate(binding) = &generation.binding else {
            return Err(ListingError::ReviewRequired.into());
        };
        let profile = generation
            .review
            .estate
            .as_ref()
            .context("Missing estate profile")?;
        let path = self.generation_path(current);
        let ledger: crate::estate_pack::EstateLedger = read_json(&path.join("private.json"))?;
        match (&profile.sample, &ledger.sample) {
            (crate::estate_pack::SampleCommitment::None, None) => {}
            (
                crate::estate_pack::SampleCommitment::Standalone { name, size, sha256 },
                Some(sample),
            ) => {
                ensure!(
                    name.as_str() == sample.entry.name
                        && *size == sample.size
                        && *sha256 == sample.sha256,
                    ListingError::StaleGeneration
                );
            }
            _ => return Err(ListingError::StaleGeneration.into()),
        }
        profile
            .check_artifacts(&generation.review.staged_artifacts)
            .context(ListingError::StaleGeneration)?;
        ensure!(
            digest(&ledger)? == profile.local_manifest_sha256 && ledger.pack_id == current.pack_id,
            ListingError::StaleGeneration
        );
        let authority = binding
            .authority
            .as_ref()
            .ok_or(ListingError::StaleGeneration)?;
        ensure!(
            profile.authority_revision == authority.stamp.revision
                && profile.authority_validity.as_ref() == Some(&authority.mandate)
                && profile.card.role == authority.stamp.role
                && profile.card.authority_statement == authority.stamp.authority_statement
                && profile.card.authority_document_sha256
                    == authority.stamp.authority_document_sha256,
            ListingError::StaleGeneration
        );
        let scope = binding.destination_scope.clone();
        let review = if accepted || path.join("accepted.json").try_exists()? {
            self.accepted_review(generation)?
        } else {
            generation.review
        };
        Ok((review, path.join("payload"), ledger, scope))
    }
}

impl ReviewStore {
    pub(crate) fn lock_estate<'a>(
        &'a self,
        policy: &'a ListingPolicy,
        current: &CurrentReview,
    ) -> Result<PackReview<'a>> {
        crate::listing_commands::require_estate(policy)?;
        self.lock_pack(policy, current.pack_id, false, None)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EstateTransferState {
    Fresh,
    Pending,
    Complete,
}

#[derive(Debug)]
pub(crate) struct EstateDestinationCollision;

impl std::fmt::Display for EstateDestinationCollision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Estate destination was occupied during exclusive creation. Stage a new package before retrying.")
    }
}

impl std::error::Error for EstateDestinationCollision {}

impl PackReview<'_> {
    pub(crate) fn invalidate_estate(&self, current: &CurrentReview) -> Result<()> {
        self.estate_payload(current, false)?;
        self.invalidate(current, "seller requested estate rebuild")
    }

    pub(crate) fn estate_staging_root(&self) -> &Path {
        &self.store.root
    }

    pub(crate) fn estate_destination_root(
        &self,
        current: &CurrentReview,
        root: &Path,
    ) -> Result<()> {
        let generation = self.validate(current, true)?;
        let GenerationBinding::Estate(binding) = generation.binding else {
            return Err(ListingError::ReviewRequired.into());
        };
        let db = self
            .store
            .open_estate_database(binding.inventory_generation)?;
        let mut query = db.prepare("SELECT path FROM inventory_roots")?;
        let paths = query.query_map([], |row| row.get::<_, String>(0))?;
        for path in paths {
            let path = PathBuf::from(path?);
            ensure!(
                !root.starts_with(&path) && !path.starts_with(root),
                "Estate destination overlaps an inventory root"
            );
        }
        ensure!(
            !root.starts_with(&self.store.root) && !self.store.root.starts_with(root),
            "Estate destination overlaps the private review store"
        );
        Ok(())
    }

    pub(crate) fn estate_intent(
        &self,
        current: &CurrentReview,
        destination: &str,
        before_create: impl FnOnce() -> Result<()>,
    ) -> Result<(TransferIntent, EstateTransferState)> {
        self.check_accepted(current)?;
        let path = self.generation_path(current);
        let mut found = None;
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("transfer-") || !name.ends_with(".json") {
                continue;
            }
            let intent: TransferIntent = read_json(&entry.path())?;
            let stored = intent
                .destination
                .as_deref()
                .context("Missing estate transfer destination")?;
            ensure!(
                intent.current == *current && intent.destination_commitment == digest(&stored)?,
                ListingError::StaleGeneration
            );
            if stored == destination {
                ensure!(found.is_none(), "Duplicate estate transfer intent");
                ensure!(
                    !path
                        .join(format!("estate-collision-{}.json", intent.job_id))
                        .try_exists()?,
                    EstateDestinationCollision
                );
                let state = if path
                    .join(format!("completed-{}.json", intent.job_id))
                    .try_exists()?
                {
                    EstateTransferState::Complete
                } else {
                    EstateTransferState::Pending
                };
                found = Some((intent, state));
            } else if !stored.starts_with("package:") && !destination.starts_with("package:") {
                anyhow::bail!("This pack is already bound to another seller-storage destination");
            }
        }
        if let Some(found) = found {
            Ok(found)
        } else {
            before_create()?;
            Ok((
                self.record_transfer_intent_at(
                    current,
                    digest(&destination)?,
                    Some(destination.into()),
                )?,
                EstateTransferState::Fresh,
            ))
        }
    }

    pub(crate) fn estate_reject_collision(&self, intent: &TransferIntent) -> Result<()> {
        write_json(
            &self
                .generation_path(&intent.current)
                .join(format!("estate-collision-{}.json", intent.job_id)),
            &intent.destination_commitment,
        )?;
        Err(EstateDestinationCollision.into())
    }

    pub(crate) fn estate_completed(
        &self,
        intent: &TransferIntent,
        evidence: &impl Serialize,
    ) -> Result<()> {
        self.check_policy()?;
        #[cfg(all(debug_assertions, feature = "listing-preview-harness"))]
        ensure!(
            !transfer_fault_enabled(
                cfg!(feature = "listing-preview-harness"),
                cfg!(debug_assertions),
                std::env::var_os("VZ_TEST_LOST_TRANSFER_RECEIPT").as_deref(),
            ),
            "injected lost transfer receipt"
        );
        let entry = self
            .generation_path(&intent.current)
            .join(format!("estate-receipt-{}.json", intent.job_id));
        let committed = digest(&(intent, evidence))?;
        if entry.try_exists()? {
            let stored: serde_json::Value = read_json(&entry)?;
            ensure!(
                digest(&stored)? == digest(evidence)?,
                "Estate destination verification changed"
            );
        } else {
            write_json(&entry, evidence)?;
        }
        self.record_completed_transfer(intent, committed)?;
        Ok(())
    }
}

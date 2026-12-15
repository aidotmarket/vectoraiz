//! Shared native command boundary. No command can accept a caller's payload
//! path in lieu of a frozen generation, or bypass preview availability.
use crate::{
    listing_policy::{ListingError, ListingPolicy},
    review::ListingReview,
    review_store::{CurrentReview, ReviewStore},
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Required binding for packaging and every destination. An arbitrary pack
/// directory or pack UUID is never a substitute for this exact generation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListingReference {
    pub store: PathBuf,
    pub library: PathBuf,
    pub current: CurrentReview,
}

/// All synchronous transfer entries retain these guards through destination
/// writes/readback, promotion and durable completion. Only frozen, accepted,
/// sanitizer-certified generations expose a payload to an adapter.
pub(crate) fn with_reviewed<T>(
    reference: Option<&ListingReference>,
    run: impl FnOnce(
        &crate::review_store::NativePackReview<'_>,
        &CurrentReview,
        &Path,
        &[String],
    ) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let policy = crate::listing_policy::system();
    policy.require_preview()?;
    let reference = reference.ok_or(ListingError::ReviewRequired)?;
    let store = ReviewStore::open(&reference.store)?;
    let pack = store.lock_native_current(policy, &reference.current, &reference.library)?;
    let (payload, terms) = pack.reviewed_payload(&reference.current)?;
    run(&pack, &reference.current, &payload, &terms)
}

/// Additive structured IPC error; stale generations remain distinguishable
/// from managed denial and the default-off feature flag.
#[derive(Debug, Serialize)]
pub struct ListingFailure {
    pub code: ListingError,
    pub reason: String,
}

impl From<anyhow::Error> for ListingFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            code: error
                .downcast_ref::<ListingError>()
                .copied()
                .unwrap_or(ListingError::OperationFailed),
            reason: format!("{error:#}"),
        }
    }
}

impl std::fmt::Display for ListingFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.reason)
    }
}
impl std::error::Error for ListingFailure {}

pub fn review(
    policy: &ListingPolicy,
    store: &Path,
    library: &Path,
    current: &CurrentReview,
    accept: bool,
) -> Result<ListingReview, ListingFailure> {
    let run = || -> anyhow::Result<ListingReview> {
        policy.require_preview()?;
        let store = ReviewStore::open(store)?;
        let pack = store.lock_native_current(policy, current, library)?;
        if accept {
            pack.check_sanitizer(current)?;
            pack.accept(current)
        } else {
            pack.inspect(current)
        }
    };
    run().map_err(Into::into)
}

pub fn invalidate(
    policy: &ListingPolicy,
    reference: &ListingReference,
) -> Result<(), ListingFailure> {
    let run = || -> anyhow::Result<()> {
        policy.require_preview()?;
        let store = ReviewStore::open(&reference.store)?;
        let pack = store.lock_native_current(policy, &reference.current, &reference.library)?;
        pack.begin_rebuild()
    };
    run().map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estate_authority_commands_require_managed_policy_before_preview() {
        use crate::listing_policy::{ManagedPolicy, PolicySource};
        struct Fixed(ManagedPolicy);
        impl PolicySource for Fixed {
            fn read(&self) -> ManagedPolicy {
                self.0
            }
        }
        let root = tempfile::tempdir().unwrap();
        let store = ReviewStore::open(&root.path().canonicalize().unwrap().join("review")).unwrap();
        let id = uuid::Uuid::new_v4();
        let inputs = serde_json::from_value(serde_json::json!({
            "selection":{"item_ids":[1]}, "card_edits":{"description":"","source_description":""},
            "sample_choice":{"mode":"none"},
        }))
        .unwrap();
        let hash = crate::estate_pack::hash(b"fixture").unwrap();
        for (managed, expected) in [
            (ManagedPolicy::Denied, ListingError::PolicyDenied),
            (ManagedPolicy::Invalid, ListingError::PolicyUnreadable),
            (ManagedPolicy::Allowed, ListingError::PreviewDisabled),
        ] {
            if managed == ManagedPolicy::Allowed
                && crate::listing_policy::estate_broker_preview_on()
            {
                continue;
            }
            let policy = ListingPolicy::new(std::sync::Arc::new(Fixed(managed)));
            let mandate = serde_json::from_value(serde_json::json!({
                "role":"broker", "authority_statement":"Reviewed mandate.", "estate_id":"id",
                "estate_name":"estate", "seller_name":"seller", "scope":id,
                "valid_from":"2020-01-01", "last_valid_day":null, "document_ref":"/missing",
                "document_sha256":hash, "scope_and_basis_attested":true
            }))
            .unwrap();
            let results = [
                estate_authority_scope(
                    &policy,
                    &store,
                    id,
                    &BTreeSet::from([1]),
                    Path::new("/missing"),
                )
                .map(|_| ()),
                estate_review_authority(&policy, &store, id, mandate, vec![], &inputs, root.path())
                    .map(|_| ()),
                estate_withdraw_authority(&policy, &store, id, &hash),
            ];
            for result in results {
                assert_eq!(
                    result.unwrap_err().downcast_ref::<ListingError>(),
                    Some(&expected)
                );
            }
        }
    }

    #[test]
    fn unrelated_errors_do_not_claim_the_generation_is_stale() {
        let error = ListingFailure::from(anyhow::anyhow!("destination cannot be read"));
        assert_eq!(error.code, ListingError::OperationFailed);
        let stale = ListingFailure::from(anyhow::Error::from(ListingError::StaleGeneration));
        assert_eq!(stale.code, ListingError::StaleGeneration);
    }
}

pub fn require_estate(
    policy: &ListingPolicy,
) -> Result<crate::listing_policy::PolicyLease, ListingError> {
    let lease = policy.policy_lease()?;
    policy.require_preview()?;
    if !crate::listing_policy::estate_broker_preview_on() {
        return Err(ListingError::PreviewDisabled);
    }
    lease.check(policy)?;
    Ok(lease)
}

use crate::estate_authority::{
    EstateAuthorityReview, EstateAuthorityScope, EstateCustodyEntry, EstateMandateV1,
    EstateReviewInputs,
};
use crate::review::Sha256;
use std::collections::BTreeSet;

pub fn estate_authority_scope(
    policy: &ListingPolicy,
    store: &ReviewStore,
    generation: uuid::Uuid,
    ids: &BTreeSet<i64>,
    document: &Path,
) -> anyhow::Result<EstateAuthorityScope> {
    let lease = require_estate(policy)?;
    store.estate_authority_scope(generation, ids, document, &|| Ok(lease.check(policy)?))
}

#[allow(clippy::too_many_arguments)]
pub fn estate_review_authority(
    policy: &ListingPolicy,
    store: &ReviewStore,
    generation: uuid::Uuid,
    mandate: EstateMandateV1<uuid::Uuid>,
    custody_records: Vec<EstateCustodyEntry<usize>>,
    inputs: &EstateReviewInputs,
    runtime: &Path,
) -> anyhow::Result<EstateAuthorityReview> {
    let lease = require_estate(policy)?;
    store.review_estate_authority(
        generation,
        mandate,
        custody_records,
        inputs,
        runtime,
        &|| Ok(lease.check(policy)?),
    )
}

pub fn estate_withdraw_authority(
    policy: &ListingPolicy,
    store: &ReviewStore,
    generation: uuid::Uuid,
    revision: &Sha256,
) -> anyhow::Result<()> {
    let lease = require_estate(policy)?;
    store.withdraw_estate_authority(generation, revision, &|| Ok(lease.check(policy)?))
}

#[derive(Serialize)]
pub struct EstateReviewReference {
    pub current: CurrentReview,
    pub review: ListingReview,
    pub member_index: crate::estate_pack::MemberIndex,
}

#[allow(clippy::too_many_arguments)]
pub fn estate_stage_review(
    policy: &ListingPolicy,
    store: &ReviewStore,
    generation: uuid::Uuid,
    inputs: EstateReviewInputs,
    authority_revision: Option<Sha256>,
    context: crate::review_build::EstateBuildContext,
    check: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<EstateReviewReference> {
    require_estate(policy)?;
    let (current, review, member_index) = crate::review_build::raw_estate::stage(
        store,
        policy,
        generation,
        inputs,
        &authority_revision.ok_or(ListingError::ReviewRequired)?,
        context,
        check,
    )?;
    Ok(EstateReviewReference {
        current,
        review,
        member_index,
    })
}

pub fn estate_load(
    policy: &ListingPolicy,
    store: &ReviewStore,
    current: &CurrentReview,
) -> anyhow::Result<EstateReviewReference> {
    let guard = store.lock_estate(policy, current)?;
    let (review, _, ledger, _) = guard.estate_payload(current, false)?;
    Ok(EstateReviewReference {
        current: current.clone(),
        review,
        member_index: ledger.index(),
    })
}

pub fn estate_accept(
    policy: &ListingPolicy,
    store: &ReviewStore,
    current: &CurrentReview,
) -> anyhow::Result<ListingReview> {
    require_estate(policy)?;
    let guard = store.lock_estate(policy, current)?;
    guard.estate_payload(current, false)?;
    guard.accept(current)
}

pub fn estate_invalidate(
    policy: &ListingPolicy,
    store: &ReviewStore,
    current: &CurrentReview,
) -> anyhow::Result<()> {
    require_estate(policy)?;
    store
        .lock_estate(policy, current)?
        .invalidate_estate(current)
}

#[derive(Serialize)]
pub struct EstatePreview {
    pub name: String,
    pub value: String,
    pub next_member: Option<usize>,
    pub sample_transform_count: u64,
}

pub fn estate_preview(
    policy: &ListingPolicy,
    store: &ReviewStore,
    current: &CurrentReview,
    member: usize,
    sample: bool,
) -> anyhow::Result<EstatePreview> {
    use anyhow::{ensure, Context};
    use std::{fs::File, io::Read};
    require_estate(policy)?;
    let guard = store.lock_estate(policy, current)?;
    let (_, payload, ledger, _) = guard.estate_payload(current, false)?;
    let mut bytes = Vec::new();
    let (record, next_member) = if sample {
        let record = ledger
            .sample
            .as_ref()
            .context("Review has no standalone sample")?;
        File::open(payload.join(&record.entry.name))?
            .take(record.size + 1)
            .read_to_end(&mut bytes)?;
        (record, None)
    } else {
        let record = ledger
            .members
            .get(member)
            .context("No such reviewed member")?;
        let mut archive =
            zip::ZipArchive::new(File::open(payload.join(crate::estate_pack::ZIP_NAME))?)?;
        archive
            .by_name(&record.entry.name)?
            .take(record.size + 1)
            .read_to_end(&mut bytes)?;
        (
            record,
            (member + 1 < ledger.members.len()).then_some(member + 1),
        )
    };
    ensure!(
        record.size == bytes.len() as u64 && crate::estate_pack::hash(&bytes)? == record.sha256,
        ListingError::StaleGeneration
    );
    guard.check_policy()?;
    Ok(EstatePreview {
        name: record.entry.name.clone(),
        value: String::from_utf8(bytes)?,
        next_member,
        sample_transform_count: ledger.sample_transform_count,
    })
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EstateDestination {
    Package {
        directory: PathBuf,
    },
    Gateway {
        gateway_source: PathBuf,
    },
    Bucket {
        endpoint: String,
        bucket: String,
        region: String,
    },
}

pub fn estate_transfer(
    policy: &ListingPolicy,
    store: &ReviewStore,
    current: &CurrentReview,
    target: EstateDestination,
) -> anyhow::Result<serde_json::Value> {
    use anyhow::{ensure, Context};
    require_estate(policy)?;
    let guard = store.lock_estate(policy, current)?;
    let (review, payload, ledger, scope) = guard.estate_payload(current, true)?;
    let profile = review.estate.context("Missing estate review")?;
    let artifact = payload.join(crate::estate_pack::ZIP_NAME);
    let zip = profile.zip.staged();
    if profile.card.retentions > 0 {
        ensure!(
            scope.is_some(),
            "Retained data requires a reviewed destination scope"
        );
    }
    match target {
        EstateDestination::Package { directory } => crate::export::estate_folder(
            &guard,
            current,
            &artifact,
            &zip,
            &directory,
            false,
            scope.as_deref(),
        ),
        EstateDestination::Gateway { gateway_source } => crate::export::estate_folder(
            &guard,
            current,
            &artifact,
            &zip,
            &gateway_source,
            true,
            scope.as_deref(),
        ),
        EstateDestination::Bucket {
            endpoint,
            bucket,
            region,
        } => {
            for identifier in [&endpoint, &bucket, &region] {
                crate::sanitize::check_identifier(identifier, &ledger.identity_terms)?;
            }
            crate::s3::upload_estate(
                &guard,
                current,
                &artifact,
                &zip,
                &endpoint,
                &bucket,
                &region,
                scope.as_deref(),
            )
        }
    }
}

//! Local mandate, provenance and release commitments for a reviewed estate.
use crate::{
    estate_pack::{AuthorityRole, AuthorityStamp, CardEdits, EstateSelection, SampleChoice},
    listing_policy::ListingError,
    review::Sha256,
};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Days, Months, NaiveDate, SecondsFormat, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256 as Hasher;
use std::{collections::BTreeSet, path::PathBuf};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EstateScopeKind {
    Source,
    Item,
    Child,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EstateScopeEntry {
    pub kind: EstateScopeKind,
    pub id: i64,
    pub revision: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EstateMandateV1<S = BTreeSet<EstateScopeEntry>> {
    pub role: AuthorityRole,
    pub authority_statement: String,
    pub estate_id: String,
    pub estate_name: String,
    pub seller_name: String,
    pub scope: S,
    #[serde(deserialize_with = "date_only")]
    pub valid_from: NaiveDate,
    #[serde(default, deserialize_with = "optional_date_only")]
    pub last_valid_day: Option<NaiveDate>,
    pub document_sha256: Sha256,
    pub document_ref: PathBuf,
    #[serde(default)]
    pub evidence_refs: Vec<PathBuf>,
    pub scope_and_basis_attested: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EstateCustodyEntry<S = EstateScopeEntry> {
    pub source: S,
    pub received_on: NaiveDate,
    pub action: String,
    pub actor: String,
    pub recorded_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EstateReviewInputs {
    pub selection: EstateSelection,
    pub card_edits: CardEdits,
    pub sample_choice: SampleChoice,
}

/// The C5 wire shape. The local release deadline is deliberately separate.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EstateAuthorityValidity {
    pub valid_from: String,
    pub valid_until: Option<String>,
    pub scope_review_sha256: Sha256,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EstateAuthorityReview {
    pub stamp: AuthorityStamp,
    pub mandate: EstateAuthorityValidity,
}

#[derive(Serialize)]
pub struct EstateAuthorityScope {
    pub scope_ref: Uuid,
    pub source_count: usize,
    pub item_count: usize,
    pub child_count: usize,
    pub document_sha256: Sha256,
}

impl EstateMandateV1<Uuid> {
    pub(crate) fn resolve(self, scope: BTreeSet<EstateScopeEntry>) -> EstateMandateV1 {
        EstateMandateV1 {
            role: self.role,
            authority_statement: self.authority_statement,
            estate_id: self.estate_id,
            estate_name: self.estate_name,
            seller_name: self.seller_name,
            scope,
            valid_from: self.valid_from,
            last_valid_day: self.last_valid_day,
            document_sha256: self.document_sha256,
            document_ref: self.document_ref,
            evidence_refs: self.evidence_refs,
            scope_and_basis_attested: self.scope_and_basis_attested,
        }
    }
}

impl EstateCustodyEntry<usize> {
    pub(crate) fn resolve(self, source: EstateScopeEntry) -> EstateCustodyEntry {
        EstateCustodyEntry {
            source,
            received_on: self.received_on,
            action: self.action,
            actor: self.actor,
            recorded_at: self.recorded_at,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct LocalAuthority {
    pub review: EstateAuthorityReview,
    pub evidence: AuthorityEvidence,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct AuthorityEvidence {
    pub mandate: EstateMandateV1,
    pub custody: Vec<EstateCustodyEntry>,
    pub confirmed_at: DateTime<Utc>,
    pub inputs: Sha256,
    pub scan: Sha256,
    pub selected: BTreeSet<i64>,
}

fn parse_date(value: &str) -> Result<NaiveDate> {
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d")?;
    ensure!(
        value.len() == 10 && !value.starts_with("0000-") && date.to_string() == value,
        "Use a Gregorian YYYY-MM-DD date"
    );
    Ok(date)
}

fn date_only<'de, D: serde::Deserializer<'de>>(input: D) -> Result<NaiveDate, D::Error> {
    parse_date(&String::deserialize(input)?).map_err(serde::de::Error::custom)
}

fn optional_date_only<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<NaiveDate>, D::Error> {
    Option::<String>::deserialize(input)?
        .as_deref()
        .map(parse_date)
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn midnight(date: NaiveDate) -> Result<DateTime<Utc>> {
    ensure!(
        date.format("%Y-%m-%d").to_string().len() == 10,
        "Invalid mandate calendar date"
    );
    Ok(date
        .and_hms_opt(0, 0, 0)
        .context("Invalid mandate date")?
        .and_utc())
}

fn bounds(
    from: NaiveDate,
    last: Option<NaiveDate>,
) -> Result<(DateTime<Utc>, Option<DateTime<Utc>>)> {
    let from = midnight(from)?;
    let until = last
        .map(|day| {
            midnight(
                day.checked_add_days(Days::new(1))
                    .context("Invalid last valid day")?,
            )
        })
        .transpose()?;
    ensure!(
        until.is_none_or(|until| from < until),
        "Mandate ends before it starts"
    );
    Ok((from, until))
}

pub fn estate_authority_deadline(
    valid_until: Option<DateTime<Utc>>,
    latest_confirmation: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
    valid_until.map_or_else(
        || {
            latest_confirmation
                .checked_add_months(Months::new(12))
                .context("Invalid confirmation anniversary")
        },
        Ok,
    )
}

fn timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Secs, true)
}

impl EstateMandateV1 {
    pub(crate) fn check_time(&self, confirmed: DateTime<Utc>, now: DateTime<Utc>) -> Result<()> {
        let (from, until) = bounds(self.valid_from, self.last_valid_day)?;
        ensure!(
            from <= confirmed
                && confirmed <= now
                && now < estate_authority_deadline(until, confirmed)?,
            "Estate authority is outside its validity period"
        );
        Ok(())
    }

    pub(crate) fn validate(
        &self,
        required: &BTreeSet<EstateScopeEntry>,
        custody: &[EstateCustodyEntry],
        now: DateTime<Utc>,
    ) -> Result<()> {
        ensure!(
            self.scope_and_basis_attested
                && [
                    &self.estate_id,
                    &self.estate_name,
                    &self.seller_name,
                    &self.authority_statement
                ]
                .iter()
                .all(|value| !value.trim().is_empty())
                && self.estate_id.len() <= 512
                && self.estate_name.len() <= 512
                && self.seller_name.len() <= 512
                && self.authority_statement.len() <= 1536
                && self.evidence_refs.iter().all(|path| path.is_absolute()),
            "Complete and attest the reviewed estate mandate"
        );
        ensure!(
            !required.is_empty() && required.is_subset(&self.scope),
            "The mandate does not cover every selected source, item and child revision"
        );
        ensure!(
            custody
                .iter()
                .all(|entry| self.scope.contains(&entry.source)
                    && entry.received_on <= entry.recorded_at.date_naive()
                    && entry.recorded_at <= now
                    && !entry.actor.trim().is_empty()
                    && !entry.action.trim().is_empty())
                && self
                    .scope
                    .iter()
                    .filter(|entry| entry.kind == EstateScopeKind::Source)
                    .all(|source| custody.iter().any(|entry| &entry.source == source)),
            "Complete provenance for each covered source"
        );
        self.check_time(now, now)
    }

    pub(crate) fn withdrawal_id(&self) -> Result<Sha256> {
        crate::review_store::digest(&(
            &self.estate_id,
            &self.document_sha256,
            self.valid_from,
            self.last_valid_day,
        ))
    }
}

pub(crate) fn commit(
    key: &[u8],
    generation: Uuid,
    authority: &AuthorityEvidence,
    serial: Uuid,
) -> Result<EstateAuthorityReview> {
    let mandate = &authority.mandate;
    let (from, until) = bounds(mandate.valid_from, mandate.last_valid_day)?;
    let mut mac = Hmac::<Hasher>::new_from_slice(key)?;
    mac.update(b"vectoraiz estate scope and review v1\0");
    mac.update(&serde_json::to_vec(&(
        generation,
        serial,
        mandate,
        &authority.custody,
        &authority.inputs,
        &authority.scan,
        authority.confirmed_at,
    ))?);
    let revision: Sha256 = format!("{:x}", mac.finalize().into_bytes())
        .try_into()
        .map_err(anyhow::Error::msg)?;
    Ok(EstateAuthorityReview {
        stamp: AuthorityStamp {
            revision: revision.clone(),
            role: mandate.role,
            authority_statement: mandate.authority_statement.clone(),
            authority_document_sha256: mandate.document_sha256.clone(),
        },
        mandate: EstateAuthorityValidity {
            valid_from: timestamp(from),
            valid_until: until.map(timestamp),
            scope_review_sha256: revision,
        },
    })
}

pub(crate) fn check_selection(inputs: &EstateReviewInputs) -> Result<()> {
    let ids = &inputs.selection.item_ids;
    ensure!(
        !ids.is_empty()
            && ids.len() <= crate::estate_pack::MAX_ITEMS
            && ids.iter().all(|id| *id > 0),
        "Choose eligible inventory items within the review limit"
    );
    if let SampleChoice::Standalone { item_id, .. } = inputs.sample_choice {
        ensure!(ids.contains(&item_id), ListingError::StaleGeneration);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    #[derive(Deserialize)]
    struct UtcVector {
        from: NaiveDate,
        last_valid_day: Option<NaiveDate>,
        confirmed: DateTime<Utc>,
        valid_from: String,
        valid_until: Option<String>,
        deadline: String,
    }

    fn mandate(from: NaiveDate, last: Option<NaiveDate>) -> EstateMandateV1 {
        EstateMandateV1 {
            role: AuthorityRole::Administrator,
            estate_id: "private-estate-id".into(),
            estate_name: "private-estate-name".into(),
            seller_name: "private-seller-name".into(),
            authority_statement: "Reviewed mandate.".into(),
            scope: BTreeSet::new(),
            valid_from: from,
            last_valid_day: last,
            document_sha256: crate::estate_pack::hash(b"document").unwrap(),
            document_ref: "/private/mandate.fixture".into(),
            evidence_refs: vec!["/private/evidence.fixture".into()],
            scope_and_basis_attested: true,
        }
    }

    #[test]
    fn estate_authority_utc_vectors() {
        let vectors: Vec<UtcVector> =
            serde_json::from_str(include_str!("../tests/fixtures/estate_authority_utc.json"))
                .unwrap();
        let second = TimeDelta::seconds(1);
        for vector in vectors {
            let mandate = mandate(vector.from, vector.last_valid_day);
            let (from, until) = bounds(mandate.valid_from, mandate.last_valid_day).unwrap();
            let deadline = estate_authority_deadline(until, vector.confirmed).unwrap();
            assert_eq!(timestamp(from), vector.valid_from);
            assert_eq!(until.map(timestamp), vector.valid_until);
            assert_eq!(timestamp(deadline), vector.deadline);
            assert!(mandate.check_time(from - second, from - second).is_err());
            assert!(mandate.check_time(from, from).is_ok());
            assert!(mandate.check_time(from, from + second).is_ok());
            assert!(mandate
                .check_time(vector.confirmed, deadline - second)
                .is_ok());
            assert!(mandate.check_time(vector.confirmed, deadline).is_err());
            assert!(mandate
                .check_time(vector.confirmed, deadline + second)
                .is_err());
        }
        assert!(parse_date("2024-2-9").is_err());
        assert!(parse_date("2100-02-29").is_err());
        assert!(parse_date("2024-02-29T00:00:00Z").is_err());
        assert!(bounds(
            parse_date("9999-12-31").unwrap(),
            Some(parse_date("9999-12-31").unwrap())
        )
        .is_err());
    }

    #[test]
    fn estate_mandate_must_cover_child_and_exact_revision() {
        let now: DateTime<Utc> = "2024-02-29T01:02:03Z".parse().unwrap();
        let mut mandate = mandate(now.date_naive(), None);
        let source = EstateScopeEntry {
            kind: EstateScopeKind::Source,
            id: 1,
            revision: "root-revision".into(),
        };
        let child = EstateScopeEntry {
            kind: EstateScopeKind::Child,
            id: 2,
            revision: "child-revision".into(),
        };
        let scope = BTreeSet::from([source.clone(), child.clone()]);
        let custody = [EstateCustodyEntry {
            source: source.clone(),
            received_on: now.date_naive(),
            action: "received".into(),
            actor: "private reviewer".into(),
            recorded_at: now,
        }];
        mandate.scope.insert(source);
        assert!(mandate.validate(&scope, &custody, now).is_err());
        mandate.scope.insert(EstateScopeEntry {
            revision: "stale-child-revision".into(),
            ..child.clone()
        });
        assert!(mandate.validate(&scope, &custody, now).is_err());
        mandate.scope.insert(child);
        assert!(mandate.validate(&scope, &[], now).is_err());
        assert!(mandate.validate(&scope, &custody, now).is_ok());
    }

    #[test]
    fn authority_commitment_binds_local_inputs_without_exposing_them() {
        let generation = Uuid::new_v4();
        let serial = Uuid::new_v4();
        let now = "2024-02-29T01:02:03Z".parse().unwrap();
        let mut evidence = AuthorityEvidence {
            mandate: mandate(parse_date("2024-02-29").unwrap(), None),
            custody: vec![],
            confirmed_at: now,
            inputs: crate::estate_pack::hash(b"original selection, sample and reviewable text")
                .unwrap(),
            scan: crate::estate_pack::hash(b"original scan and retained-PII basis").unwrap(),
            selected: BTreeSet::from([1]),
        };
        let key = [7; 32];
        let original = commit(&key, generation, &evidence, serial).unwrap();
        let rendered = serde_json::to_string(&original).unwrap();
        for secret in [
            "private-estate-id",
            "private-estate-name",
            "private-seller-name",
            "mandate.fixture",
            "evidence.fixture",
            "selection",
            "retained-PII",
        ] {
            assert!(!rendered.contains(secret));
        }
        assert_ne!(
            original,
            commit(&[9; 32], generation, &evidence, serial).unwrap()
        );
        let mutations: [fn(&mut AuthorityEvidence); 9] = [
            |record| record.mandate.role = AuthorityRole::Broker,
            |record| record.mandate.authority_statement.push_str(" Changed."),
            |record| {
                record.mandate.document_sha256 =
                    crate::estate_pack::hash(b"different bytes").unwrap()
            },
            |record| record.mandate.valid_from = parse_date("2024-02-28").unwrap(),
            |record| {
                record.mandate.scope.insert(EstateScopeEntry {
                    kind: EstateScopeKind::Child,
                    id: 2,
                    revision: "child-revision".into(),
                });
            },
            |record| record.inputs = crate::estate_pack::hash(b"edited selection").unwrap(),
            |record| record.inputs = crate::estate_pack::hash(b"edited sample").unwrap(),
            |record| record.inputs = crate::estate_pack::hash(b"edited text").unwrap(),
            |record| record.scan = crate::estate_pack::hash(b"changed retention basis").unwrap(),
        ];
        for mutation in mutations {
            let saved = serde_json::to_vec(&evidence).unwrap();
            mutation(&mut evidence);
            assert_ne!(
                original,
                commit(&key, generation, &evidence, serial).unwrap()
            );
            evidence = serde_json::from_slice(&saved).unwrap();
        }
    }
}

use super::spill::Spill;
use super::{Mode, PiiScrubPolicy};
use anyhow::{ensure, Result};
use hmac::{Hmac, Mac};
use regex::Regex;
use sha2::Sha256;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::{atomic::AtomicBool, LazyLock},
};
use unicode_normalization::UnicodeNormalization;

static NEVER_CANCEL: AtomicBool = AtomicBool::new(false);

pub type Kind = &'static str;
pub const EMAIL: Kind = "EMAIL";
pub const PHONE: Kind = "PHONE";
pub const IBAN: Kind = "IBAN";
pub const CARD: Kind = "CREDIT_CARD";
pub const ID: Kind = "NATIONAL_ID";
pub const IP: Kind = "IP_ADDRESS";
pub const ADDRESS: Kind = "ADDRESS";
pub const PERSON: Kind = "PERSON";
pub const TERM: Kind = "BLOCKLIST_TERM";
const SSN_COLUMN: Kind = "ssn";

fn tag(kind: Kind) -> Kind {
    match kind {
        CARD => "CARD",
        ID => "ID",
        IP => "IP",
        TERM => "TERM",
        _ => kind,
    }
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static PII pattern")
}

#[derive(Default)]
struct TextFlags {
    has_digit: bool,
    has_at: bool,
    has_colon: bool,
    has_eq: bool,
    has_dot: bool,
    has_newline: bool,
    has_upper: bool,
}

impl TextFlags {
    fn scan(text: &str) -> Self {
        let mut flags = Self::default();
        for &b in text.as_bytes() {
            flags.has_digit |= b.is_ascii_digit();
            flags.has_at |= b == b'@';
            flags.has_colon |= b == b':';
            flags.has_eq |= b == b'=';
            flags.has_dot |= b == b'.';
            flags.has_newline |= b == b'\n';
            // Conservatively include every possible Unicode uppercase letter.
            flags.has_upper |= b.is_ascii_uppercase() || b >= 0x80;
        }
        flags
    }

    fn has_label_separator(&self) -> bool {
        self.has_colon || self.has_eq
    }
}

// Keep each necessary condition alongside its regex, in reservation order.
type Pattern = (Kind, fn(&TextFlags) -> bool, Regex);
static PATTERNS: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    vec![
        (
            EMAIL,
            |flags| flags.has_at,
            regex(
                r"(?i)[\p{L}0-9.!#$%&'*+/=?^_{|}~-]+@(?:[\p{L}0-9-]+\.)+(?:xn--[a-z0-9-]{1,59}|[\p{L}]{2,63})\b",
            ),
        ),
        (
            IP,
            |flags| flags.has_colon || (flags.has_digit && flags.has_dot),
            regex(r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b|(?i)(?:[a-f0-9]{0,4}:){2,7}[a-f0-9]{0,4}"),
        ),
        (
            ID,
            |flags| flags.has_digit,
            regex(
                r"\b[0-9]{3}[- ][0-9]{2}[- ][0-9]{4}\b|\b[12][ ]?[0-9]{2}[ ]?[0-9]{2}[ ]?(?:[0-9]{2}|2[AB])[ ]?[0-9]{3}[ ]?[0-9]{3}[ ]?[0-9]{2}\b|\b[0-9]{9}\b",
            ),
        ),
        (
            ADDRESS,
            TextFlags::has_label_separator,
            regex(
                r"(?im)\b(?:street(?: address)?|address|adresse|straat|postcode|postal code|zip code|zipcode|code postal|city|ville|woonplaats)\s*[:=][ \t]*([^\r\n;|]+)",
            ),
        ),
        (
            ADDRESS,
            |flags| flags.has_digit,
            regex(
                r"\bVia[ \t]+(?:[\p{L}\p{M}'’.-]+[ \t]+){1,5}[0-9]{1,5}[a-z]?,[ \t]*[0-9]{5}[ \t]+[\p{L}\p{M} .'-]{2,30}",
            ),
        ),
        (
            ADDRESS,
            |flags| flags.has_digit,
            regex(
                r"(?i)\b(?:Calle|Avenida|Avda\.?|Paseo|Plaza|Rua)[ \t]+(?:[\p{L}\p{M}'’.-]+[ \t]+){1,5}[0-9]{1,5}[a-z]?\b(?:,[ \t]*[0-9]{4,5}[ \t]+[\p{L}\p{M} .'-]{2,30})?",
            ),
        ),
        (
            ADDRESS,
            |flags| flags.has_digit,
            regex(
                r"(?i)\b(?:[\p{L}\p{M}'’.-]+[ \t]+){0,3}[\p{L}\p{M}'’.-]*(?:straat|laan|weg|plein|gracht|kade|dijk|singel|straße|strasse|str\.?|allee|platz|gasse)[ \t]+[0-9]{1,5}[a-z]?,[ \t]*(?:[1-9][0-9]{3}[ \t]*[a-z]{2}|[0-9]{5})[ \t]+[\p{L}\p{M}.'-]{2,30}(?:,[ \t]*[\p{L}\p{M}.'-]{2,30})?",
            ),
        ),
        (
            ADDRESS,
            |flags| flags.has_digit,
            regex(
                r"(?i)\b[0-9]{1,5}[a-z]?[ \t]+(?:[\p{L}\p{M}0-9'’.-]+[ \t]+){0,5}(?:street|st\.?|road|rd\.?|avenue|ave\.?|lane|ln\.?|drive|dr\.?|boulevard|blvd\.?|terrace|court|place|way|close|square|highway|parkway|(?:rue|avenue|boulevard|chemin|quai|place)[ \t]+(?:[\p{L}\p{M}'’.-]+[ \t]+){0,4}[\p{L}\p{M}'’.-]+),[ \t]*(?:[a-z]{1,2}[0-9][a-z0-9]?[ \t]*[0-9][a-z]{2}|[0-9]{5}[ \t]+[\p{L}\p{M} .'-]{2,30}|[\p{L}\p{M} .'-]{2,30},[ \t]*[a-z]{2}[ \t]+[0-9]{5}(?:-[0-9]{4})?)\b",
            ),
        ),
        (
            PERSON,
            |flags| flags.has_upper,
            regex(
                r"\b(?:Dr|Mr|Mrs|Ms|Miss|Prof|Herr|Frau|Mme|Mlle|Dhr|Mevr)\.?[ \t]+(\p{Lu}[\p{L}\p{M}'’-]+(?:[ \t]+(?:van|von|der|den|del|de|la|le|du|\p{Lu}[\p{L}\p{M}'’-]+)){1,4})\b",
            ),
        ),
        (
            PERSON,
            |flags| flags.has_newline && flags.has_upper,
            regex(
                r"(?i)\b(?:best|regards|kind regards|sincerely|thanks|many thanks|cheers),?[ \t]*\r?\n[ \t]*((?-i:\p{Lu}[\p{L}\p{M}'’-]+(?:[ \t]+\p{Lu}[\p{L}\p{M}'’-]+){1,3}))",
            ),
        ),
        (
            PERSON,
            TextFlags::has_label_separator,
            regex(
                r"(?im)\b(?:__)?(?:full[ _-]?name|first[ _-]?name|last[ _-]?name|surname|name|nom|prénom|naam|contact(?: person)?|employee|customer|author|staff|person|coordinator|escalation[^:\r\n]{0,30}contact|billing contact|lead|manager|director|prepared by|signed by|schedule for|attn|attention)(?:\*\*|__)?[ \t]*[:=](?:\*\*|__)?[ \t]*(?:\*\*|__)?([\p{L}\p{M}][\p{L}\p{M}0-9'’ .-]*)",
            ),
        ),
    ]
});
static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\[(?:EMAIL|PHONE|IBAN|CARD|ID|IP|ADDRESS|PERSON|TERM)(?:_[0-9]{3,})?\]")
});
static SSN: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)\b(?:SSN|social security number)\s*[:=]\s*([0-9]{9})\b"));

pub fn column_hint(name: &str) -> Option<Kind> {
    let name = name.to_lowercase().replace(['_', '-', '.'], " ");
    let name = name.trim();
    if name.contains("email") || name.contains("e mail") {
        Some(EMAIL)
    } else if name.contains("phone")
        || name.contains("mobile")
        || name.contains("telephone")
        || matches!(name, "tel" | "gsm" | "telefoon" | "mobiel" | "tél" | "fax")
    {
        Some(PHONE)
    } else if name.contains("iban") {
        Some(IBAN)
    } else if name.contains("card number") || name.contains("credit card") {
        Some(CARD)
    } else if matches!(name, "ssn" | "social security number") {
        Some(SSN_COLUMN)
    } else if matches!(name, "bsn" | "nir" | "national id") {
        Some(ID)
    } else if matches!(name, "ip" | "ip address" | "ipv4" | "ipv6") {
        Some(IP)
    } else if name.contains("address")
        || name.contains("street")
        || matches!(
            name,
            "postcode"
                | "postal code"
                | "zip code"
                | "zip"
                | "city"
                | "adresse"
                | "straat"
                | "code postal"
                | "woonplaats"
        )
    {
        Some(ADDRESS)
    } else if matches!(
        name,
        "name"
            | "first name"
            | "last name"
            | "full name"
            | "firstname"
            | "lastname"
            | "surname"
            | "given name"
            | "family name"
            | "customer name"
            | "employee name"
            | "contact name"
            | "person"
            | "contact"
            | "author"
            | "staff"
            | "nom"
            | "prénom"
            | "naam"
            | "voornaam"
            | "achternaam"
    ) {
        Some(PERSON)
    } else {
        None
    }
}

fn iban(value: &str) -> bool {
    let clean = value.replace([' ', '-'], "").to_ascii_uppercase();
    if !(15..=34).contains(&clean.len()) || !clean.is_ascii() {
        return false;
    }
    let expected = match &clean[..2] {
        "NL" => 18,
        "DE" => 22,
        "FR" => 27,
        "GB" => 22,
        "BE" => 16,
        "ES" => 24,
        "IT" => 27,
        "CH" => 21,
        "AT" => 20,
        "IE" => 22,
        _ => clean.len(),
    };
    if clean.len() != expected {
        return false;
    }
    let mut remainder = 0;
    for byte in clean[4..].bytes().chain(clean[..4].bytes()) {
        remainder = if byte.is_ascii_digit() {
            (remainder * 10 + u32::from(byte - b'0')) % 97
        } else {
            (remainder * 100 + u32::from(byte - b'A' + 10)) % 97
        };
    }
    remainder == 1
}

fn card(value: &str) -> bool {
    let digits: Vec<_> = value
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| b - b'0')
        .collect();
    (13..=19).contains(&digits.len())
        && digits[0] != 0
        && digits
            .iter()
            .rev()
            .enumerate()
            .map(|(i, &d)| {
                let doubled = d * 2;
                u32::from(if i % 2 == 0 {
                    d
                } else if doubled > 9 {
                    doubled - 9
                } else {
                    doubled
                })
            })
            .sum::<u32>()
            % 10
            == 0
}

fn national(value: &str, ssn: bool) -> bool {
    let clean = value.replace([' ', '-'], "");
    if clean.len() == 15 {
        let number = clean[..13].replace("2A", "19").replace("2B", "18");
        return number
            .parse::<u64>()
            .is_ok_and(|n| clean[13..].parse::<u64>() == Ok(97 - n % 97));
    }
    if clean.len() != 9 {
        return false;
    }
    if ssn || value.len() != 9 {
        return !matches!(&clean[..3], "000" | "666")
            && !clean.starts_with('9')
            && &clean[3..5] != "00"
            && &clean[5..] != "0000";
    }
    clean != "000000000"
        && clean
            .bytes()
            .enumerate()
            .map(|(i, b)| i32::from(b - b'0') * if i == 8 { -1 } else { 9 - i as i32 })
            .sum::<i32>()
            % 11
            == 0
}

fn terms(values: &[String]) -> Result<Vec<Regex>> {
    ensure!(values.len() <= 1024, "Too many terms");
    let mut terms: Vec<_> = values
        .iter()
        .map(|s| s.trim().nfc().collect::<String>())
        .filter(|s| !s.is_empty())
        .collect();
    terms.sort_by_key(|s| std::cmp::Reverse(s.len()));
    terms.dedup();
    terms
        .into_iter()
        .map(|s| {
            ensure!(s.len() <= 1024, "Term too long");
            Ok(Regex::new(&format!("(?i){}", regex::escape(&s)))?)
        })
        .collect()
}

fn propagates(value: &str) -> bool {
    value.chars().filter(|c| c.is_alphanumeric()).count() >= 3
        && !matches!(
            value.to_lowercase().as_str(),
            "n/a"
                | "na"
                | "unknown"
                | "none"
                | "null"
                | "january"
                | "february"
                | "march"
                | "april"
                | "may"
                | "june"
                | "july"
                | "august"
                | "september"
                | "october"
                | "november"
                | "december"
                | "monday"
                | "tuesday"
                | "wednesday"
                | "thursday"
                | "friday"
                | "saturday"
                | "sunday"
        )
}

pub(super) fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || unicode_normalization::char::is_combining_mark(c)
}

pub(super) fn word_ranges(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut chars = text.char_indices();
    std::iter::from_fn(move || {
        let (start, _) = chars.find(|&(_, c)| word(c))?;
        let end = chars
            .find(|&(_, c)| !word(c))
            .map_or(text.len(), |(i, _)| i);
        Some(start..end)
    })
}

pub(super) fn bounded(text: &str, range: Range<usize>) -> bool {
    !text[..range.start].chars().next_back().is_some_and(word)
        && !text[range.end..].chars().next().is_some_and(word)
}

pub(super) fn kind_from_str(value: &str) -> rusqlite::Result<Kind> {
    [EMAIL, PHONE, IBAN, CARD, ID, IP, ADDRESS, PERSON, TERM]
        .into_iter()
        .find(|&kind| kind == value)
        .ok_or(rusqlite::Error::InvalidQuery)
}

pub(super) enum Entry {
    Original(String, Kind),
    Local(String),
    Name(String),
}

#[derive(Default)]
struct Discovery {
    originals: BTreeMap<String, Kind>,
    locals: BTreeSet<String>,
    names: BTreeSet<String>,
}

impl Discovery {
    fn len(&self) -> usize {
        self.originals.len() + self.locals.len() + self.names.len()
    }

    fn insert(&mut self, entry: Entry) {
        match entry {
            Entry::Original(value, kind) => {
                self.originals.entry(value).or_insert(kind);
            }
            Entry::Local(k) => {
                self.locals.insert(k);
            }
            Entry::Name(k) => {
                self.names.insert(k);
            }
        }
    }

    fn migrate(self, spill: &Spill) -> Result<()> {
        for (value, kind) in self.originals {
            spill.insert(Entry::Original(value, kind))?;
        }
        for k in self.locals {
            spill.insert(Entry::Local(k))?;
        }
        for k in self.names {
            spill.insert(Entry::Name(k))?;
        }
        Ok(())
    }

    fn collect(
        text: &str,
        has_upper: bool,
        spans: &BTreeMap<usize, (usize, Option<Kind>)>,
        mut add: impl FnMut(Entry) -> Result<()>,
    ) -> Result<()> {
        for (&start, &(end, kind)) in spans {
            let Some(kind) = kind else { continue };
            let value = &text[start..end];
            if kind == EMAIL {
                if let Some((local, _)) = value.split_once('@') {
                    add(Entry::Local(
                        local.to_lowercase().replace(['.', '_', '-'], ""),
                    ))?;
                }
            }
            if propagates(value)
                && (!matches!(kind, ADDRESS | PERSON) || value.contains(char::is_alphabetic))
            {
                add(Entry::Original(value.to_owned(), kind))?;
            }
        }
        // Lowercase particles can only connect two uppercase name endpoints.
        if !has_upper {
            return Ok(());
        }
        static WORD: LazyLock<Regex> = LazyLock::new(|| {
            regex(r"\b(?:\p{Lu}[\p{L}\p{M}'’-]+|van|von|der|de|del|la|den|du|le)\b")
        });
        let mut words = Vec::new();
        let mut end = 0;
        for word in WORD.find_iter(text) {
            if !words.is_empty()
                && !text[end..word.start()]
                    .chars()
                    .all(|c| matches!(c, ' ' | '\t'))
            {
                words.clear();
            }
            if word.as_str().starts_with(char::is_uppercase) {
                for &start in words.iter().rev() {
                    if text[start..].starts_with(char::is_uppercase) {
                        add(Entry::Name(text[start..word.end()].to_owned()))?;
                    }
                }
            }
            if words.len() == 4 {
                words.remove(0);
            }
            words.push(word.start());
            end = word.end();
        }
        Ok(())
    }
}

pub(super) fn correlated_with(
    name: &str,
    mut has_local: impl FnMut(&str) -> rusqlite::Result<bool>,
) -> rusqlite::Result<bool> {
    let lower = name.to_lowercase();
    let mut words = lower.split_whitespace();
    let first = words.next().unwrap();
    let initial = first.chars().next().unwrap();
    let rest: Vec<_> = words.collect();
    let surname = rest.last().unwrap();
    let initials: String = rest.iter().filter_map(|s| s.chars().next()).collect();
    Ok(has_local(&format!("{first}{surname}"))?
        || has_local(&format!("{initial}{surname}"))?
        || has_local(&format!("{first}{initials}"))?
        || has_local(&format!("{initial}{initials}"))?
        || has_local(&format!("{first}{}", rest.concat()))?)
}

pub struct Detector {
    allow: Vec<Regex>,
    block: Vec<Regex>,
    key: Option<[u8; 32]>,
    numbers: BTreeMap<(Kind, [u8; 32]), usize>,
    next: BTreeMap<Kind, usize>,
    token_limit: usize,
    discovery_limit: usize,
    spill: Option<Spill>,
    discovery_spilled: bool,
    numbers_spilled: bool,
    spill_failed: bool,
    us: bool,
    batch: Discovery,
    pending: Option<Discovery>,
    matcher: Option<aho_corasick::AhoCorasick>,
    kinds: Vec<Kind>,
}

impl Detector {
    pub fn new(policy: &PiiScrubPolicy) -> Result<Self> {
        let key = if policy.mode == Mode::RelationalTokens {
            let mut key = [0; 32];
            getrandom::fill(&mut key).map_err(|_| anyhow::anyhow!("Randomness unavailable"))?;
            Some(key)
        } else {
            None
        };
        Ok(Self {
            allow: terms(&policy.allowlist_terms)?,
            block: terms(&policy.blocklist_terms)?,
            key,
            numbers: BTreeMap::new(),
            next: BTreeMap::new(),
            token_limit: 100_000,
            discovery_limit: 50_000,
            spill: None,
            discovery_spilled: false,
            numbers_spilled: false,
            spill_failed: false,
            batch: Discovery::default(),
            pending: None,
            matcher: None,
            kinds: Vec::new(),
            us: policy.locale == Some(super::Locale::Us),
        })
    }

    #[cfg(test)]
    pub fn set_limits(&mut self, token_limit: usize, discovery_limit: usize) {
        assert!(token_limit > 0 && discovery_limit > 0);
        self.token_limit = token_limit;
        self.discovery_limit = discovery_limit;
    }

    #[cfg(test)]
    pub fn scratch_path(&self) -> Option<&std::path::Path> {
        self.spill.as_ref().map(Spill::path)
    }

    // Cell callbacks are infallible. A failed store poisons the detector until
    // the enclosing pass checks it, before any output can be published.
    pub fn check_spill(&self) -> Result<()> {
        ensure!(!self.spill_failed, "PII scratch storage failed");
        Ok(())
    }

    fn storage(&mut self) -> Result<&mut Spill> {
        if self.spill.is_none() {
            self.spill = Some(Spill::new()?);
        }
        Ok(self.spill.as_mut().unwrap())
    }

    fn replacement(&mut self, kind: Kind, value: &str) -> Result<String> {
        let Some(key) = &self.key else {
            return Ok(format!("[{}]", tag(kind)));
        };
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("fixed key size");
        mac.update(kind.as_bytes());
        mac.update(&[0]);
        let normalized = if value.is_ascii() {
            value.to_ascii_lowercase()
        } else {
            value.nfc().collect::<String>().to_lowercase()
        };
        if matches!(kind, PHONE | CARD | ID | IBAN) {
            mac.update(
                normalized
                    .replace([' ', '-', '.', '(', ')', '/'], "")
                    .as_bytes(),
            );
        } else {
            mac.update(normalized.as_bytes());
        }
        let mac = mac.finalize().into_bytes().into();
        let number = self.number(kind, mac)?;
        Ok(format!("[{}_{:03}]", tag(kind), number))
    }

    fn number(&mut self, kind: Kind, mac: [u8; 32]) -> Result<usize> {
        if let Some(&number) = self.numbers.get(&(kind, mac)) {
            return Ok(number);
        }
        if self.numbers.len() >= self.token_limit {
            if !self.numbers_spilled {
                let numbers = std::mem::take(&mut self.numbers);
                let spill = self.storage()?;
                spill.begin_numbers()?;
                for ((kind, mac), number) in numbers {
                    spill.insert_number(kind, &mac, number)?;
                }
                self.numbers_spilled = true;
            }
            self.numbers.clear();
        }
        let spill = self.spill.as_ref().filter(|_| self.numbers_spilled);
        let existing = match spill {
            Some(db) => db.number(kind, &mac)?,
            None => None,
        };
        let number = if let Some(number) = existing {
            number
        } else {
            let next = self.next.entry(kind).or_default();
            *next += 1;
            if let Some(db) = spill {
                db.insert_number(kind, &mac, *next)?;
            }
            *next
        };
        self.numbers.insert((kind, mac), number);
        Ok(number)
    }

    pub fn matches(&mut self, value: &str) -> bool {
        let mut detected = false;
        self.replace(value, None, true, |_, _, _| detected = true);
        detected || self.spill_failed
    }

    pub fn begin_discovery(&mut self) {
        self.pending = Some(Discovery::default());
        if self.discovery_spilled && self.spill.as_mut().unwrap().begin_source().is_err() {
            self.spill_failed = true;
        }
    }

    pub fn finish_source(&mut self, scanned: bool) {
        let source = self.pending.take().unwrap();
        if self.discovery_spilled {
            if self.spill.as_ref().unwrap().finish_source(scanned).is_err() {
                self.spill_failed = true;
            }
        } else if scanned {
            self.batch.originals.extend(source.originals);
            self.batch.locals.extend(source.locals);
            self.batch.names.extend(source.names);
        }
    }

    fn add(&mut self, entry: Entry) -> Result<()> {
        if self.discovery_spilled {
            return self.spill.as_ref().unwrap().insert(entry);
        }
        let pending = self.pending.as_mut().unwrap();
        pending.insert(entry);
        if self.batch.len() + pending.len() > self.discovery_limit {
            // Commit the previous sources before opening the current savepoint,
            // even when a single source crosses the budget mid-cell.
            let pending = std::mem::take(pending);
            let batch = std::mem::take(&mut self.batch);
            let spill = self.storage()?;
            spill.begin_source()?;
            batch.migrate(spill)?;
            spill.finish_source(true)?;
            spill.begin_source()?;
            pending.migrate(spill)?;
            self.discovery_spilled = true;
        }
        Ok(())
    }

    pub fn prepare_matcher(&mut self) -> Result<()> {
        self.check_spill()?;
        ensure!(self.pending.is_none(), "Unfinished discovery source");
        if self.discovery_spilled {
            self.matcher = None;
            self.kinds.clear();
            return self.spill.as_mut().unwrap().prepare_matcher();
        }
        // An address can occur in a later file than the corresponding name.
        // Resolve candidates only after collecting all eligible email headers and cells.
        for name in std::mem::take(&mut self.batch.names) {
            if correlated_with(&name, |k| Ok(self.batch.locals.contains(k)))? {
                self.batch.originals.entry(name).or_insert(PERSON);
            }
        }
        self.batch.locals.clear();
        let originals = std::mem::take(&mut self.batch.originals);
        if !originals.is_empty() {
            self.kinds = originals.values().copied().collect();
            self.matcher = Some(
                aho_corasick::AhoCorasick::builder()
                    .ascii_case_insensitive(true)
                    .build(originals.keys())?,
            );
        }
        Ok(())
    }

    pub fn discovering(&self) -> bool {
        self.pending.is_some()
    }

    pub fn replace(
        &mut self,
        text: &str,
        hint: Option<Kind>,
        readback: bool,
        found: impl FnMut(Kind, &str, &str),
    ) -> String {
        self.replace_cancellable(text, hint, readback, &NEVER_CANCEL, found)
    }

    pub fn replace_cancellable(
        &mut self,
        text: &str,
        hint: Option<Kind>,
        readback: bool,
        cancel: &AtomicBool,
        found: impl FnMut(Kind, &str, &str),
    ) -> String {
        if text.is_ascii() {
            return self.replace_text(text, text, hint, readback, cancel, found);
        }
        let normalized = text.nfc().collect::<String>();
        self.replace_text(&normalized, &normalized, hint, readback, cancel, found)
    }

    pub fn path_segment(&mut self, segment: &str, readback: bool) -> String {
        // Match literal terms and identifiers (including email addresses) first.
        // A second view gives multi-word names the same spelling as in content.
        let original = self.replace(segment, None, readback, |_, _, _| {});
        let words = original.replace(['_', '-'], " ");
        self.replace_text(
            &words,
            &original,
            None,
            readback,
            &NEVER_CANCEL,
            |_, _, _| {},
        )
    }

    fn replace_text(
        &mut self,
        text: &str,
        spelling: &str,
        hint: Option<Kind>,
        readback: bool,
        cancel: &AtomicBool,
        mut found: impl FnMut(Kind, &str, &str),
    ) -> String {
        if self.spill_failed {
            return String::new();
        }
        // Protected spans act as placeholders without introducing sentinel text
        // that could collide with input or seller terms.
        let mut protected = BTreeMap::new();
        let mut blocks = Vec::new();
        for pattern in &self.block {
            blocks.extend(pattern.find_iter(text).map(|m| m.range()));
        }
        for pattern in &self.allow {
            for m in pattern.find_iter(text) {
                if blocks
                    .iter()
                    .any(|r| r.start < m.end() && m.start() < r.end)
                {
                    continue;
                }
                let left = text[..m.start()].chars().next_back();
                let right = text[m.end()..].chars().next();
                if left.is_some_and(char::is_alphanumeric)
                    || right.is_some_and(char::is_alphanumeric)
                {
                    continue;
                }
                reserve(&mut protected, m.range(), None);
            }
        }
        let flags = TextFlags::scan(text);
        let has_token = spelling.as_bytes().contains(&b'[');
        if has_token {
            for m in TOKEN.find_iter(spelling) {
                reserve(&mut protected, m.range(), None);
            }
        }
        let mut groups = Vec::new();
        let mut phones = Vec::new();
        if flags.has_digit {
            groups.extend(GROUP.find_iter(text));
            let excluded = nonphones(text, &groups);
            phones = phone_candidates(text, hint, &groups, &excluded, &protected);
            cards(text, &groups, &excluded, &phones, &mut protected);
            if flags.has_label_separator() {
                for captures in SSN.captures_iter(text) {
                    let m = captures.get(1).unwrap();
                    if national(m.as_str(), true) {
                        reserve(&mut protected, m.range(), Some(ID));
                    }
                }
            }
        }
        for (kind, required, pattern) in PATTERNS.iter() {
            if !required(&flags) {
                continue;
            }
            for captures in pattern.captures_iter(text) {
                let m = captures.get(1).unwrap_or_else(|| captures.get(0).unwrap());
                let value = m.as_str().trim_end();
                let value = if matches!(*kind, PERSON | ADDRESS) {
                    value.trim_end_matches(['.', ' ', '-'])
                } else {
                    value
                };
                let valid = match *kind {
                    IP => {
                        let boundary = |c: char| c.is_alphanumeric() || matches!(c, '_' | ':');
                        !text[..m.start()].chars().next_back().is_some_and(boundary)
                            && !text[m.end()..].chars().next().is_some_and(boundary)
                            && (value.matches(':').count() != 2
                                || value.bytes().any(|b| b.is_ascii_digit())
                                || value.starts_with("::")
                                || value.ends_with("::"))
                            && value.parse::<std::net::IpAddr>().is_ok()
                    }
                    ID => national(
                        value,
                        hint == Some(SSN_COLUMN) || self.us && hint != Some(ID),
                    ),
                    _ => true,
                };
                if valid {
                    let range = m.start()..m.start() + value.len();
                    if matches!(*kind, PERSON | ADDRESS | EMAIL) {
                        label_spans(text, &mut protected, range, kind);
                    } else {
                        reserve(&mut protected, range, Some(*kind));
                    }
                }
            }
        }
        if flags.has_digit {
            numbers(text, &groups, &phones, &mut protected);
        }
        blocks.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::new();
        for range in blocks {
            if let Some(last) = merged.last_mut().filter(|last| range.start < last.end) {
                last.end = last.end.max(range.end);
            } else {
                merged.push(range);
            }
        }
        for range in merged {
            let kind = if hint == Some(PERSON) { PERSON } else { TERM };
            // A detector may already cover part of the block. Preserve that
            // entity's type, but cover every remaining non-allowlisted part.
            let mut cursor = range.start;
            let mut gaps = Vec::new();
            for (&start, &(end, _)) in protected.range(..range.end) {
                if start > cursor {
                    gaps.push(cursor..start);
                }
                cursor = cursor.max(end);
            }
            if cursor < range.end {
                gaps.push(cursor..range.end);
            }
            for gap in gaps {
                let part = &text[gap.clone()];
                let trimmed = part.trim();
                if !trimmed.chars().any(char::is_alphanumeric) {
                    continue;
                }
                let start = gap.start + part.len() - part.trim_start().len();
                reserve(&mut protected, start..start + trimmed.len(), Some(kind));
            }
        }
        // Check boundaries before choosing the longest match. An invalid
        // shorter prefix must not hide a valid overlapping original.
        if let Some(matcher) = &self.matcher {
            let mut matches: Vec<_> = matcher
                .find_overlapping_iter(text)
                .filter(|m| bounded(text, m.range()))
                .collect();
            matches.sort_by_key(|m| (m.start(), std::cmp::Reverse(m.len())));
            for m in matches {
                reserve(
                    &mut protected,
                    m.range(),
                    Some(self.kinds[m.pattern().as_usize()]),
                );
            }
        } else if let Some(spill) = self.spill.as_ref().filter(|db| db.has_originals()) {
            let result = spill.visit_matches(text, cancel, |start, end, kind| {
                reserve(&mut protected, start..end, Some(kind))
            });
            if result.is_err() {
                self.spill_failed = true;
                return String::new();
            }
        }
        if let Some(kind) = hint {
            let kind = if kind == SSN_COLUMN { ID } else { kind };
            label_spans(text, &mut protected, 0..text.len(), kind);
        }
        if self.pending.is_some() {
            if Discovery::collect(text, flags.has_upper, &protected, |entry| self.add(entry))
                .is_err()
            {
                self.spill_failed = true;
                return String::new();
            }
            return spelling.to_owned();
        }
        if readback && flags.has_digit && has_token {
            // A term token glued to an otherwise ambiguous number can leave a
            // phone identifier behind. Treat the residual as a verification
            // failure without classifying bare IDs in ordinary text as phones.
            static RESIDUAL: LazyLock<Regex> =
                LazyLock::new(|| regex(r"\[TERM(?:_[0-9]{3,})?\]([0-9]{10,15})\b"));
            for captures in RESIDUAL.captures_iter(text) {
                reserve(
                    &mut protected,
                    captures.get(1).unwrap().range(),
                    Some(PHONE),
                );
            }
        }
        let mut result = String::new();
        let mut cursor = 0;
        for (start, (end, kind)) in protected {
            let Some(kind) = kind else { continue };
            let original = &text[start..end];
            let after = if readback {
                String::new()
            } else {
                let Ok(replacement) = self.replacement(kind, original) else {
                    self.spill_failed = true;
                    return String::new();
                };
                replacement
            };
            found(kind, original, &after);
            result.push_str(&spelling[cursor..start]);
            result.push_str(&after);
            cursor = end;
        }
        result.push_str(&spelling[cursor..]);
        result
    }
}

static GROUP: LazyLock<Regex> = LazyLock::new(|| regex(r"\+?\(?[0-9]+\)?"));

struct Exclusions {
    dates: BTreeMap<usize, usize>,
    isbns: BTreeMap<usize, usize>,
    boundaries: BTreeSet<usize>,
}

fn nonphones(text: &str, groups: &[regex::Match<'_>]) -> Exclusions {
    // A leading-zero area code followed by local groups (e.g. 0475/12.24.56)
    // is not a year-first date.
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        regex(
            r"\b(?:(?:0?[1-9]|[12][0-9]|3[01])[./-](?:0?[1-9]|[12][0-9]|3[01])[./-][12][0-9]{3}|[12][0-9]{3}[./-](?:0?[1-9]|1[0-2])[./-](?:0?[1-9]|[12][0-9]|3[01]))(?:[ T][0-9]{1,2}:[0-9]{2}(?::[0-9]{2})?)?\b",
        )
    });
    static ISBN: LazyLock<Regex> =
        LazyLock::new(|| regex(r"(?i)\bISBN(?:-1[03])?\s*[:=]?\s*(?:[0-9][ -]?){9,12}[0-9X]\b"));
    // Keep an isolated price or rating separate from a neighbouring dotted
    // number, including when their concatenation happens to pass Luhn.
    let mut boundaries = BTreeSet::new();
    let mut previous = None;
    for run in groups.chunk_by(|a, b| &text[a.end()..b.start()] == ".") {
        let start = run[0].start();
        if let Some((end, count)) = previous {
            if &text[end..start] == " " && matches!((count, run.len()), (2, 3..) | (3.., 2)) {
                boundaries.insert(start);
            }
        }
        previous = Some((run.last().unwrap().end(), run.len()));
    }
    Exclusions {
        dates: DATE.find_iter(text).map(|m| (m.start(), m.end())).collect(),
        isbns: ISBN.find_iter(text).map(|m| (m.start(), m.end())).collect(),
        boundaries,
    }
}

fn overlaps(excluded: &BTreeMap<usize, usize>, start: usize, end: usize) -> bool {
    excluded
        .range(..end)
        .next_back()
        .is_some_and(|(_, &to)| to > start)
}

fn cards(
    text: &str,
    groups: &[regex::Match<'_>],
    excluded: &Exclusions,
    phones: &[Vec<usize>],
    spans: &mut BTreeMap<usize, (usize, Option<Kind>)>,
) {
    // Prefer a complete four-group card over a coincidental Luhn match
    // including adjacent quantities, expiry dates or other identifiers.
    let mut candidates = Vec::new();
    for (i, first) in groups.iter().enumerate() {
        let start = first.start();
        let mut end = start;
        let mut digits = 0;
        let mut fours = true;
        for group in &groups[i..] {
            if end != start
                && (!matches!(&text[end..group.start()], " " | "-" | ".")
                    || excluded.boundaries.contains(&group.start())
                    || group.as_str().starts_with(['+', '('])
                    || text[..end].ends_with(')'))
            {
                break;
            }
            let size = group.as_str().bytes().filter(u8::is_ascii_digit).count();
            digits += size;
            if digits > 19 {
                break;
            }
            fours &= size == 4;
            end = group.end();
            if digits >= 13
                && !overlaps(&excluded.dates, start, end)
                && !overlaps(&excluded.isbns, start, end)
                && card(&text[start..end])
            {
                let priority = if digits == 16 && (fours || end == first.end()) {
                    0
                } else {
                    1
                };
                // A phone has at most 15 digits. Look back for a first phone
                // containing this start, then require the card to cross into
                // a complete second phone without extending past it.
                if priority != 0
                    && phones[i.saturating_sub(14)..=i].iter().any(|ends| {
                        ends.iter().any(|&next| {
                            next > i
                                && next < groups.len()
                                && groups[next].start() < end
                                && phones[next]
                                    .last()
                                    .is_some_and(|&after| groups[after - 1].end() >= end)
                        })
                    })
                {
                    continue;
                }
                candidates.push((priority, start, end));
            }
        }
    }
    candidates.sort_unstable();
    for (_, start, end) in candidates {
        reserve(spans, start..end, Some(CARD));
    }
}

fn numbers(
    text: &str,
    groups: &[regex::Match<'_>],
    phones: &[Vec<usize>],
    spans: &mut BTreeMap<usize, (usize, Option<Kind>)>,
) {
    static IBAN_START: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\b[A-Z]{2}[0-9]{2}"));
    static IBAN_BODY: LazyLock<Regex> =
        LazyLock::new(|| regex(r"(?i)^[A-Z]{2}[0-9]{2}(?:[ -]?[A-Z0-9]){11,30}"));
    for start in IBAN_START.find_iter(text) {
        let tail = &text[start.start()..];
        if let Some(m) = IBAN_BODY.find(tail) {
            if let Some(end) = (15..=m.end()).rev().find(|&end| {
                tail.as_bytes()[end - 1].is_ascii_alphanumeric()
                    && tail
                        .as_bytes()
                        .get(end)
                        .is_none_or(|b| !b.is_ascii_alphanumeric())
                    && iban(&tail[..end])
            }) {
                reserve(spans, start.start()..start.start() + end, Some(IBAN));
            }
        }
    }
    let mut i = 0;
    while i < groups.len() {
        let start = groups[i].start();
        let mut selected = None;
        for &next in &phones[i] {
            let end = groups[next - 1].end();
            if spans
                .range(..end)
                .next_back()
                .is_some_and(|(_, (to, _))| *to > start)
            {
                break;
            }
            selected = Some(next);
            if phones.get(next).is_some_and(|ends| !ends.is_empty()) {
                break;
            }
        }
        if let Some(next) = selected {
            reserve(spans, start..groups[next - 1].end(), Some(PHONE));
            i = next;
        } else {
            i += 1;
        }
    }
}

fn phone_candidates(
    text: &str,
    hint: Option<Kind>,
    groups: &[regex::Match<'_>],
    excluded: &Exclusions,
    spans: &BTreeMap<usize, (usize, Option<Kind>)>,
) -> Vec<Vec<usize>> {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        regex(
            r"(?i)(?:tel(?:ephone|efon)?|phone(?:[ _-]+number)?|mobile|telefoon|mobiel|tél|fax)\s*[:=]?\s*$",
        )
    });
    let mut phones = vec![Vec::new(); groups.len()];
    if matches!(hint, Some(CARD | ID | SSN_COLUMN | IBAN)) {
        return phones;
    }
    let mut follows_phone = vec![false; groups.len() + 1];
    let mut invalid_card_end = 0;
    for (i, first) in groups.iter().enumerate() {
        let start = first.start();
        let prefix = &text[..start];
        let offset = prefix.char_indices().rev().nth(63).map_or(0, |(i, _)| i);
        let labelled = hint == Some(PHONE) || LABEL.is_match(&prefix[offset..]);
        let international = first.as_str().starts_with("00");
        let prefixed = first.as_str().starts_with(['+', '(']) || international;
        // A phone label can introduce a date-shaped number. Never start
        // partway through a date, including its optional time.
        if overlaps(&excluded.dates, start, first.end())
            && !(labelled && excluded.dates.contains_key(&start))
        {
            continue;
        }
        // A trailing group inside a joined number cannot independently
        // start a phone, even if it would make a longer span with a date.
        let inside_number = matches!(prefix.as_bytes(), [.., b'0'..=b'9', b'.' | b'-' | b'/']);
        if !labelled
            && !prefixed
            && (start < invalid_card_end
                || (inside_number && !follows_phone[i] && !prefix.ends_with('/')))
        {
            continue;
        }
        let joined_to_phone = follows_phone[i]
            && i > 0
            && matches!(&text[groups[i - 1].end()..start], " " | "-" | ".");
        // A short area code can start a second phone with a day-first
        // subscriber number. Keep year-first dates and timestamps separate.
        let area_code = first.as_str().starts_with('0')
            && (!joined_to_phone
                || ((2..=5).contains(&first.as_str().len())
                    && groups.get(i + 1..i + 4).is_some_and(|local| {
                        matches!(&text[first.end()..local[0].start()], " " | "/" | "-")
                            && local[0].as_str().len() <= 2
                            && excluded.dates.get(&local[0].start()) == Some(&local[2].end())
                    })));
        let mut digits = 0;
        let mut candidates = Vec::new();
        let mut sizes = Vec::new();
        let mut end = start;
        for group in &groups[i..] {
            let separator = &text[end..group.start()];
            if end != start
                && (!matches!(separator, " " | "-" | "/" | "." | "")
                    || group.as_str().starts_with('+')
                    || excluded.boundaries.contains(&group.start())
                    // A short phone prefix can precede a date-shaped local
                    // number. A complete phone can be followed by a date.
                    || (excluded.dates.contains_key(&group.start())
                        && matches!(separator, " " | "/")
                        && (digits >= 7 || !(labelled || prefixed || area_code)))
                    || (separator == "/"
                        && digits < 7
                        && group.as_str().len() >= 5
                        && !labelled
                        && !prefixed
                        // A leading-zero area code can start a second phone.
                        && (!first.as_str().starts_with('0')
                            || (joined_to_phone && group.as_str().starts_with('0')))
                        && (digits <= 2
                            || sizes.len() > 1
                            || group.as_str().starts_with('0')
                            || digits == 4)))
            {
                break;
            }
            let size = group.as_str().bytes().filter(u8::is_ascii_digit).count();
            digits += size;
            if digits > 19 {
                break;
            }
            sizes.push(size);
            end = group.end();
            if (7..=15).contains(&digits) {
                candidates.push((end, digits, sizes.len()));
            }
        }
        if !labelled && !prefixed {
            let list = sizes.len() >= 3
                && matches!(sizes[0], 3 | 4)
                && sizes.iter().all(|&size| size == sizes[0])
                && !text[start..end].contains(['-', '.', '/']);
            if list || sizes.starts_with(&[4, 4, 4, 4]) {
                invalid_card_end = end;
                continue;
            }
        }
        for (end, n, count) in candidates {
            if overlaps(&excluded.isbns, start, end)
                || spans
                    .range(..end)
                    .next_back()
                    .is_some_and(|(_, (to, _))| *to > start)
            {
                continue;
            }
            let parts = &sizes[..count];
            if international && !labelled {
                let code = first.as_str().strip_prefix("00").unwrap();
                let valid = if code.is_empty() {
                    count >= 3
                        && parts[1] <= 3
                        && matches!(groups[i + 1].as_str().as_bytes(), [b'1'..=b'9', ..])
                } else {
                    count >= 2 && code.len() <= 3 && !code.starts_with('0')
                };
                if !valid {
                    continue;
                }
            }
            let value = &text[start..end];
            if !labelled && !prefixed {
                let coordinates = value.split_once(' ').is_some_and(|(a, b)| {
                    !b.contains(' ') && a.matches('.').count() == 1 && b.matches('.').count() == 1
                });
                if coordinates {
                    continue;
                }
            }
            let decimal = count == 2 && value.contains('.');
            let grouped = count >= 2
                && !decimal
                && ((9..=12).contains(&n)
                    || (n >= 13
                        && count >= 3
                        && parts.iter().all(|&size| size <= 4)
                        && !parts.iter().all(|&size| size == 4)
                        && !parts.starts_with(&[3, 3, 4])
                        && !parts.starts_with(&[2, 2, 2, 2, 2])));
            // Stop at a complete local number before adjacent quantities.
            // Keep the last group of a local number even with a phone label
            // that permits a shorter prefix.
            if (parts == [3, 4]
                && sizes.get(2) == Some(&4)
                && !sizes[1..].starts_with(&[4, 4, 4, 4]))
                || (parts == [2, 2, 2, 2] && sizes.get(4) == Some(&2))
            {
                continue;
            }
            if labelled || prefixed || grouped {
                phones[i].push(i + count);
                follows_phone[i + count] = true;
                if matches!(parts, [3, 3, 4] | [3, 4, 4] | [5, 6] | [2, 2, 2, 2, 2]) {
                    break;
                }
            }
        }
    }
    phones
}

fn label_spans(
    text: &str,
    spans: &mut BTreeMap<usize, (usize, Option<Kind>)>,
    range: Range<usize>,
    kind: Kind,
) {
    let mut cursor = range.start;
    let mut gaps = Vec::new();
    for (&from, &(to, _)) in spans.range(..range.end) {
        if from > cursor {
            gaps.push(cursor..from);
        }
        cursor = cursor.max(to);
    }
    if cursor < range.end {
        gaps.push(cursor..range.end);
    }
    for gap in gaps {
        let part = text[gap.clone()].trim();
        if part.chars().any(char::is_alphanumeric) {
            let from = gap.start + text[gap.clone()].len() - text[gap].trim_start().len();
            reserve(spans, from..from + part.len(), Some(kind));
        }
    }
}

fn reserve(
    spans: &mut BTreeMap<usize, (usize, Option<Kind>)>,
    range: Range<usize>,
    kind: Option<Kind>,
) -> bool {
    if !range.is_empty()
        && spans
            .range(..range.end)
            .next_back()
            .is_none_or(|(_, (end, _))| *end <= range.start)
    {
        spans.insert(range.start, (range.end, kind));
        return true;
    }
    false
}

use super::{Mode, PiiScrubPolicy};
use anyhow::{ensure, Result};
use hmac::{Hmac, Mac};
use regex::Regex;
use sha2::Sha256;
use std::{collections::BTreeMap, ops::Range, sync::LazyLock};
use unicode_normalization::UnicodeNormalization;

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

static PATTERNS: LazyLock<Vec<(Kind, Regex)>> = LazyLock::new(|| {
    vec![
        (
            EMAIL,
            regex(r"(?i)[\p{L}0-9.!#$%&'*+/=?^_{|}~-]+@(?:[\p{L}0-9-]+\.)+[\p{L}]{2,63}"),
        ),
        (
            IBAN,
            regex(r"(?i)\b[A-Z]{2}[0-9]{2}(?:[ -]?[A-Z0-9]){11,30}\b"),
        ),
        (
            IP,
            regex(r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b|(?i)(?:[a-f0-9]{0,4}:){2,7}[a-f0-9]{0,4}"),
        ),
        (
            ID,
            regex(
                r"\b[0-9]{3}[- ][0-9]{2}[- ][0-9]{4}\b|\b[12][ ]?[0-9]{2}[ ]?[0-9]{2}[ ]?(?:[0-9]{2}|2[AB])[ ]?[0-9]{3}[ ]?[0-9]{3}[ ]?[0-9]{2}\b|\b[0-9]{9}\b",
            ),
        ),
        (CARD, regex(r"\b[0-9](?:[ -]?[0-9]){12,18}\b")),
        (
            PHONE,
            regex(r"(?:\+|00)?(?:\([0-9]{1,4}\)|[0-9]{1,4})(?:[ ./-]?\(?[0-9]\)?){6,14}\b"),
        ),
        (
            ADDRESS,
            regex(
                r"(?im)\b(?:street(?: address)?|address|adresse|straat|postcode|postal code|zip code|zipcode|code postal|city|ville|woonplaats)\s*[:=][ \t]*([^\r\n;|]+)",
            ),
        ),
        (
            PERSON,
            regex(
                r"(?im)\b(?:full[ _-]?name|first[ _-]?name|last[ _-]?name|surname|name|nom|prénom|naam|contact(?: person)?|employee|customer|author|staff|person)\s*[:=][ \t]*([\p{L}\p{M}][\p{L}\p{M}'’ .-]*)",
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
        || matches!(name, "tel" | "gsm")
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
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    terms.sort_by_key(|s| std::cmp::Reverse(s.len()));
    terms.dedup();
    terms
        .into_iter()
        .map(|s| {
            ensure!(s.len() <= 1024, "Term too long");
            Ok(Regex::new(&format!("(?i){}", regex::escape(s)))?)
        })
        .collect()
}

pub struct Detector {
    allow: Vec<Regex>,
    block: Vec<Regex>,
    key: Option<[u8; 32]>,
    numbers: BTreeMap<(Kind, [u8; 32]), usize>,
    next: BTreeMap<Kind, usize>,
    us: bool,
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
            us: policy.locale == Some(super::Locale::Us),
        })
    }

    fn replacement(&mut self, kind: Kind, value: &str) -> String {
        let Some(key) = &self.key else {
            return format!("[{}]", tag(kind));
        };
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("fixed key size");
        mac.update(kind.as_bytes());
        mac.update(&[0]);
        let normalized = value.nfc().collect::<String>().to_lowercase();
        if matches!(kind, PHONE | CARD | ID | IBAN) {
            mac.update(
                normalized
                    .replace([' ', '-', '.', '(', ')', '/'], "")
                    .as_bytes(),
            );
        } else {
            mac.update(normalized.as_bytes());
        }
        let number = self
            .numbers
            .entry((kind, mac.finalize().into_bytes().into()))
            .or_insert_with(|| {
                let next = self.next.entry(kind).or_default();
                *next += 1;
                *next
            });
        format!("[{}_{:03}]", tag(kind), number)
    }

    pub fn replace(
        &mut self,
        text: &str,
        hint: Option<Kind>,
        readback: bool,
        mut found: impl FnMut(Kind, &str, &str),
    ) -> String {
        // Protected spans act as placeholders without introducing sentinel text
        // that could collide with input or seller terms.
        let mut protected = BTreeMap::new();
        for pattern in &self.allow {
            for m in pattern.find_iter(text) {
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
        if readback {
            for m in TOKEN.find_iter(text) {
                reserve(&mut protected, m.range(), None);
            }
        }
        for captures in SSN.captures_iter(text) {
            let m = captures.get(1).unwrap();
            if national(m.as_str(), true) {
                reserve(&mut protected, m.range(), Some(ID));
            }
        }
        for (kind, pattern) in PATTERNS.iter() {
            for captures in pattern.captures_iter(text) {
                let m = captures.get(1).unwrap_or_else(|| captures.get(0).unwrap());
                let value = m.as_str().trim_end();
                let valid = match *kind {
                    IBAN => {
                        // A following word may have been captured as another
                        // group. Only accept a checksum-valid prefix.
                        if let Some(end) = (15..=value.len()).rev().find(|&end| {
                            value.as_bytes()[end - 1].is_ascii_alphanumeric()
                                && value
                                    .as_bytes()
                                    .get(end)
                                    .is_none_or(|b| !b.is_ascii_alphanumeric())
                                && iban(&value[..end])
                        }) {
                            reserve(&mut protected, m.start()..m.start() + end, Some(*kind));
                        }
                        continue;
                    }
                    IP => value.parse::<std::net::IpAddr>().is_ok(),
                    ID => national(
                        value,
                        hint == Some(SSN_COLUMN) || self.us && hint != Some(ID),
                    ),
                    CARD => card(value),
                    PHONE => {
                        let n = value.bytes().filter(u8::is_ascii_digit).count();
                        !text[..m.start()]
                            .chars()
                            .next_back()
                            .is_some_and(char::is_alphanumeric)
                            && (7..=15).contains(&n)
                            && (n >= 10
                                || hint == Some(PHONE)
                                || value.starts_with(['+', '('])
                                || value.contains(['-', ' ']))
                            && !value.contains("..")
                            && !matches!(hint, Some(CARD | ID | SSN_COLUMN | IBAN))
                            && !((13..=15).contains(&n)
                                && !value.starts_with(['+', '('])
                                && hint != Some(PHONE))
                    }
                    _ => true,
                };
                if valid {
                    let range = m.start()..m.start() + value.len();
                    if matches!(*kind, PERSON | ADDRESS | EMAIL) {
                        label_spans(text, &mut protected, range, *kind);
                    } else {
                        reserve(&mut protected, range, Some(*kind));
                    }
                }
            }
        }
        for pattern in &self.block {
            for m in pattern.find_iter(text) {
                reserve(
                    &mut protected,
                    m.range(),
                    Some(if hint == Some(PERSON) { PERSON } else { TERM }),
                );
            }
        }
        if let Some(kind @ (ADDRESS | PERSON)) = hint {
            label_spans(text, &mut protected, 0..text.len(), kind);
        }
        let mut result = String::new();
        let mut cursor = 0;
        for (start, (end, kind)) in protected {
            let Some(kind) = kind else { continue };
            let original = &text[start..end];
            let after = if readback {
                String::new()
            } else {
                self.replacement(kind, original)
            };
            found(kind, original, &after);
            result.push_str(&text[cursor..start]);
            result.push_str(&after);
            cursor = end;
        }
        result.push_str(&text[cursor..]);
        result
    }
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
        if part.chars().any(char::is_alphanumeric) && (kind != PERSON || !part.starts_with('_')) {
            let from = gap.start + text[gap.clone()].len() - text[gap].trim_start().len();
            reserve(spans, from..from + part.len(), Some(kind));
        }
    }
}

fn reserve(
    spans: &mut BTreeMap<usize, (usize, Option<Kind>)>,
    range: Range<usize>,
    kind: Option<Kind>,
) {
    if !range.is_empty()
        && spans
            .range(..range.end)
            .next_back()
            .is_none_or(|(_, (end, _))| *end <= range.start)
    {
        spans.insert(range.start, (range.end, kind));
    }
}

//! Decoded estate CSV values are checked before quoting and after readback.
use anyhow::{ensure, Result};
use std::sync::LazyLock;

pub const RULE: &str = "formula-apostrophe-v1";

pub fn needs_estate_csv_prefix(value: &str) -> bool {
    static LEADING_FORMAT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^\p{Cf}$").unwrap());
    value.starts_with(['\t', '\r'])
        || value
            .trim_start_matches(|c: char| {
                c.is_whitespace()
                    || c.is_control()
                    || LEADING_FORMAT.is_match(c.encode_utf8(&mut [0; 4]))
            })
            .starts_with(['=', '+', '-', '@'])
}

/// Quote every field, including empty single-cell rows. Preserve the decoded
/// bytes in cells (especially CR, leading zeros and literal apostrophes).
pub(crate) fn encode(rows: &[Vec<String>]) -> Result<Vec<u8>> {
    let mut writer = csv::WriterBuilder::new()
        .flexible(true)
        .quote_style(csv::QuoteStyle::Always)
        .from_writer(Vec::new());
    for row in rows {
        writer.write_record(row)?;
    }
    Ok(writer.into_inner()?)
}

pub(crate) fn decode(bytes: &[u8]) -> Result<Vec<Vec<String>>> {
    let rows = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(bytes)
        .records()
        .map(|record| Ok(record?.iter().map(str::to_owned).collect()))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        encode(&rows)? == bytes,
        "decoded CSV differs from its canonical reviewed encoding"
    );
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_formula_vectors() {
        for value in [
            "=1",
            "+44123",
            "-1",
            "@value",
            "\telement",
            "\relement",
            " \u{a0}+44123",
            " \u{200b}=1",
            "\n\u{1f} @value",
        ] {
            assert!(needs_estate_csv_prefix(value), "{value:?}");
            assert!(!needs_estate_csv_prefix(&format!("'{value}")));
        }
        for value in ["0001", "é", "é=1", "'=1", " \ttext", ""] {
            assert!(!needs_estate_csv_prefix(value), "{value:?}");
        }
    }

    #[test]
    fn roundtrip_ragged_rows_and_embedded_significant_bytes() {
        let rows = vec![
            vec!["é".into(), "0001".into()],
            vec!["hello, \"world\"\r\nnext".into(), "'literal".into()],
            vec!["".into()],
        ];
        assert_eq!(decode(&encode(&rows).unwrap()).unwrap(), rows);
        for malformed in [b"label\n\"unclosed".as_slice(), b"label\nvalue\"bad\n"] {
            assert!(decode(malformed).is_err());
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn backend_1363_csv_fixture_parity() {
    use std::{collections::BTreeMap, fs};
    use vz_core::estate_inventory::{self, Event, Projector, Status};

    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../tests/fixtures/estate_sample_csv_v1.json")).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    // macOS temp paths can include /var, which the no-follow scanner rejects.
    let root = scratch.path().canonicalize().unwrap().join("input");
    fs::create_dir(&root).unwrap();
    let mut cases: Vec<(&str, bool)> = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            (
                case["csv"].as_str().unwrap(),
                case["accepted"].as_bool().unwrap(),
            )
        })
        .collect();
    cases.push((fixture["sample_csv"].as_str().unwrap(), true));
    for (i, (csv, _)) in cases.iter().enumerate() {
        fs::write(root.join(format!("{i}.csv")), csv).unwrap();
    }
    let projector = Projector::new(root.join("unused-worker"), None, scratch.path().into())
        .with_inline_worker();
    let mut rows = BTreeMap::new();
    estate_inventory::scan(
        std::slice::from_ref(&root),
        None,
        &projector,
        &|| Ok(()),
        &mut |event| {
            if let Event::Row(row) = event {
                if let Some(name) = &row.relative_path {
                    rows.insert(name.clone(), row);
                }
            }
            Ok(())
        },
    )
    .unwrap();
    for (i, (csv, expected)) in cases.iter().enumerate() {
        let row = &rows[&format!("{i}.csv")];
        let accepted = if row.status == Status::Extracted {
            let result =
                estate_inventory::read_projection(&root, row, row, &projector, None, &|| Ok(()))
                    .unwrap();
            result.status == Status::Extracted
                && result
                    .units
                    .iter()
                    .all(|unit| !needs_estate_csv_prefix(&unit.value))
        } else {
            false
        };
        assert_eq!(accepted, *expected, "shared backend case {i}: {csv:?}");
    }
}

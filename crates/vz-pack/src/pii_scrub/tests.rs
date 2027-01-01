use super::*;
use std::fs;
use tempfile::TempDir;

fn fixture() -> (TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let input = base.join("input");
    fs::create_dir(&input).unwrap();
    (dir, input, base.join("output"))
}

fn run(plan: Prepared) -> ScrubProvenanceReceipt {
    let receipt = plan.run("test".into(), &AtomicBool::new(false), &mut |_| {});
    assert_eq!(receipt.status, "done", "{receipt:?}");
    assert!(receipt.zero_leak_readback_passed);
    assert_eq!(receipt.remaining_leaks_count, 0);
    receipt
}

#[test]
fn pii_scrub_checks_identifiers_and_allows_exact_phrases() {
    let policy = PiiScrubPolicy {
        mode: Mode::CategoryTags,
        allowlist_terms: vec!["Nina Ricci".into(), "Melissa".into(), "Nina".into()],
        blocklist_terms: vec!["maria".into(), "ricci".into(), "melissa".into()],
        ..Default::default()
    };
    let mut detector = Detector::new(&policy).unwrap();
    let mut replace = |s: &str| detector.replace(s, None, false, |_, _, _| {});
    assert_eq!(
        replace("Nina Ricci, MELISSA, maria_wh2, XMaria, Maria"),
        "Nina Ricci, MELISSA, [TERM]_wh2, X[TERM], [TERM]"
    );
    assert_eq!(replace("GB82 WEST 1234 5698 7654 32"), "[IBAN]");
    assert_eq!(replace("GB83WEST12345698765432"), "GB83WEST12345698765432");
    assert_eq!(replace("GB82 WEST 1234 5698 7654 32 paid"), "[IBAN] paid");
    assert_eq!(
        replace("Name: Nina Ricci and Jane"),
        "Name: Nina Ricci [PERSON]"
    );
    assert_eq!(replace("SSN: 123456789"), "SSN: [ID]");
    assert_eq!(replace("4111 1111 1111 1112"), "4111 1111 1111 1112");
    assert_eq!(replace("4111 1111 1111 1111"), "[CARD]");
    assert_eq!(replace("123-45-6789"), "[ID]");
    assert_eq!(replace("123456782"), "[ID]");
    assert_eq!(replace("123456783"), "123456783");
    let nir = 1850578006084u64;
    assert_eq!(replace(&format!("{nir}{:02}", 97 - nir % 97)), "[ID]");
    assert_eq!(replace("192.0.2.1 / 2001:db8::1"), "[IP] / [IP]");
    assert_eq!(replace("Phone: +1 (415) 555-0182"), "Phone: [PHONE]");
    assert_eq!(
        replace("Name: Jo Smith\nAddress: 8 Main Street"),
        "Name: [PERSON]\nAddress: [ADDRESS]"
    );
}

#[test]
fn pii_scrub_relational_csv_text_and_receipt() {
    let (_dir, input, output) = fixture();
    let raw = "drop,Name,Email,keep,details\nsecret,Jane Doe,jane@sample.org,keep@sample.org,\"maria_wh2, quoted\"\nsecret,Jane Doe,JANE@sample.org,keep@sample.org,ok\n";
    fs::write(input.join("customer.csv"), raw).unwrap();
    fs::write(input.join("memo.txt"), "Jane: jane@sample.org maria_wh2").unwrap();
    let policy = PiiScrubPolicy {
        column_actions: BTreeMap::from([
            ("drop".into(), Action::Drop),
            ("keep".into(), Action::Keep),
        ]),
        blocklist_terms: vec!["maria".into()],
        ..Default::default()
    };
    let prepared = preview(std::slice::from_ref(&input), &output, policy, &[]).unwrap();
    assert_eq!(prepared.preview.files_scanned, 2);
    assert_eq!(
        prepared.preview.detected_columns[1].entity_counts["PERSON"],
        2
    );
    assert!(prepared.preview.warnings.iter().any(|w| w.contains("kept")));
    let receipt = run(prepared);
    assert_eq!(receipt.columns_dropped_count, 1);
    assert_eq!(receipt.tokens_replaced_by_kind["EMAIL"], 3);
    assert_eq!(fs::read_to_string(input.join("customer.csv")).unwrap(), raw);
    let csv = fs::read_to_string(output.join("dataset-000001.csv")).unwrap();
    assert_eq!(csv,"Name,Email,keep,details\n[PERSON_001],[EMAIL_001],keep@sample.org,\"[TERM_001]_wh2, quoted\"\n[PERSON_001],[EMAIL_001],keep@sample.org,ok\n");
    let text = fs::read_to_string(output.join("dataset-000002.txt")).unwrap();
    assert_eq!(text, "Jane: [EMAIL_001] [TERM_001]_wh2");
    let serialized = serde_json::to_string(&receipt).unwrap();
    for raw in ["Jane Doe", "maria", "sample.org", "customer.csv", "secret"] {
        assert!(!serialized.contains(raw));
    }
    let mut json = serde_json::to_value(&receipt).unwrap();
    json.as_object_mut().unwrap().remove("scrub_receipt_sha256");
    assert_eq!(receipt.scrub_receipt_sha256, canonical_hash(&json).unwrap());
    assert_eq!(
        receipt.output_manifest_sha256,
        canonical_hash(&BTreeMap::from([
            ("dataset-000001.csv", sha256(csv.as_bytes())),
            ("dataset-000002.txt", sha256(text.as_bytes()))
        ]))
        .unwrap()
    );
}

#[test]
fn pii_scrub_rejects_overlap_private_and_nested_links() {
    use std::os::unix::fs::symlink;
    let (dir, input, output) = fixture();
    let root = dir.path().canonicalize().unwrap();
    let selected = root.join("alias");
    symlink(&input, &selected).unwrap();
    fs::write(input.join("file.txt"), "valid").unwrap();
    symlink("file.txt", input.join("nested.txt")).unwrap();
    let private = input.join("private");
    fs::create_dir(&private).unwrap();
    fs::write(private.join("secret.txt"), "private").unwrap();
    for bad in [&root, &input, &selected, &input.join("sub")] {
        assert!(preview(
            std::slice::from_ref(&selected),
            bad,
            Default::default(),
            &[]
        )
        .is_err());
    }
    assert!(preview(&[input.join("file.txt")], &input, Default::default(), &[]).is_err());
    assert!(resolve_source(&selected.join("private"), std::slice::from_ref(&private)).is_err());
    let plan = preview(&[selected], &output, Default::default(), &[private]).unwrap();
    assert_eq!(plan.preview.files_scanned, 1);
    assert_eq!(plan.preview.files_skipped, 2);
    assert_eq!(run(plan).files_processed, 1);
}

#[test]
fn pii_scrub_cancellation_and_changed_source_leave_no_output() {
    let (_dir, input, output) = fixture();
    let source = input.join("a.txt");
    fs::write(&source, "sample").unwrap();
    let prepare = || {
        preview(
            std::slice::from_ref(&input),
            &output,
            Default::default(),
            &[],
        )
        .unwrap()
    };
    let cancel = AtomicBool::new(false);
    let result = prepare().run("job".into(), &cancel, &mut |event| {
        if event.phase == "verifying" {
            cancel.store(true, Ordering::Release);
        }
    });
    assert_eq!(result.status, "cancelled");
    assert!(!output.exists());
    let plan = prepare();
    fs::write(source, "changed").unwrap();
    let result = plan.run("job".into(), &AtomicBool::new(false), &mut |_| {});
    assert_eq!(result.status, "failed");
    assert!(!output.exists());
}

#[test]
fn pii_scrub_rejects_output_link_swapped_during_export() {
    use std::os::unix::fs::symlink;
    let (_dir, input, output) = fixture();
    fs::create_dir(&output).unwrap();
    fs::write(input.join("a.txt"), "test").unwrap();
    let plan = preview(
        std::slice::from_ref(&input),
        &output,
        Default::default(),
        &[],
    )
    .unwrap();
    let result = plan.run("job".into(), &AtomicBool::new(false), &mut |event| {
        if event.phase == "verifying" && event.files_done == 0 {
            fs::rename(&output, output.with_extension("old")).unwrap();
            symlink(&input, &output).unwrap();
        }
    });
    assert_eq!(result.status, "failed");
    assert_eq!(fs::read_dir(input).unwrap().count(), 1);
}

#[test]
fn pii_scrub_preview_cap_and_bad_office() {
    let (_dir, input, output) = fixture();
    fs::write(input.join("a.txt"), "name@example.com\n".repeat(501)).unwrap();
    fs::write(input.join("bad.docx"), "raw private bytes").unwrap();
    let plan = preview(&[input], &output, Default::default(), &[]).unwrap();
    assert_eq!(plan.preview.sample_diffs.len(), 500);
    assert_eq!(plan.preview.files_skipped, 1);
    assert!(plan.preview.warnings.iter().any(|w| w.contains("Office")));
    let receipt = run(plan);
    assert_eq!(receipt.files_skipped, 1);
    assert!(!output.join("dataset-000002.docx").exists());
}

#[test]
fn pii_scrub_html_and_mail_strip_non_text_carriers() {
    let (_dir, input, output) = fixture();
    fs::write(
        input.join("a.html"),
        r#"<p title="secret">a@<b>example.org</b> &amp; &lt;x&gt;</p><script>hidden</script>"#,
    )
    .unwrap();
    fs::write(input.join("mail.eml"),"From: a@example.org\r\nSubject: contact a@example.org\r\nContent-Type: multipart/mixed; boundary=z\r\n\r\n--z\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\na=40example.org\r\n--z\r\nContent-Disposition: attachment; filename=\"notes.txt\"\r\n\r\nprivate\r\n--z--\r\n").unwrap();
    let plan = preview(&[input], &output, Default::default(), &[]).unwrap();
    assert_eq!(run(plan).files_processed, 2);
    let html = fs::read_to_string(output.join("dataset-000001.html")).unwrap();
    assert!(html.contains("[EMAIL_001] &amp; &lt;x&gt;"));
    assert!(!html.contains("secret") && !html.contains("hidden"));
    let mail = fs::read_to_string(output.join("dataset-000002.eml")).unwrap();
    assert_eq!(mail.matches("[EMAIL_001]").count(), 3);
    assert!(!mail.contains("private") && !mail.contains("notes.txt"));
}

#[test]
fn pii_scrub_parquet_removes_metadata_and_retains_nulls() {
    use arrow_array::{Int64Array, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use parquet::arrow::{arrow_reader::ParquetRecordBatchReaderBuilder, ArrowWriter};
    use std::{collections::HashMap, sync::Arc};
    let (_dir, input, output) = fixture();
    let metadata = HashMap::from([("author".into(), "hidden".into())]);
    let schema = Arc::new(Schema::new_with_metadata(
        vec![
            Field::new("remove", DataType::Int64, false),
            Field::new("Email", DataType::Utf8, true).with_metadata(metadata.clone()),
            Field::new("keep", DataType::Utf8, false),
        ],
        metadata,
    ));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(vec![1, 2])),
            Arc::new(StringArray::from(vec![Some("a@example.com"), None])),
            Arc::new(StringArray::from(vec!["keep@example.com", "text"])),
        ],
    )
    .unwrap();
    let mut writer = ArrowWriter::try_new(
        fs::File::create(input.join("a.parquet")).unwrap(),
        schema,
        None,
    )
    .unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let policy = PiiScrubPolicy {
        column_actions: BTreeMap::from([
            ("remove".into(), Action::Drop),
            ("keep".into(), Action::Keep),
        ]),
        ..Default::default()
    };
    let plan = preview(&[input], &output, policy, &[]).unwrap();
    assert_eq!(run(plan).columns_dropped_count, 1);
    let file = fs::File::open(output.join("dataset-000001.parquet")).unwrap();
    let mut reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .unwrap()
        .build()
        .unwrap();
    let batch = reader.next().unwrap().unwrap();
    assert_eq!(batch.num_columns(), 2);
    assert!(batch.schema().metadata().is_empty());
    assert!(batch.schema().field(0).metadata().is_empty());
    let email = batch
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(
        email.iter().collect::<Vec<_>>(),
        vec![Some("[EMAIL_001]"), None]
    );
    let keep = batch
        .column(1)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(keep.value(0), "keep@example.com");
}

#[test]
fn pii_scrub_office_rebuilds_all_three_formats() {
    use std::io::{Cursor, Read};
    use vz_core::office;
    let (_dir, input, output) = fixture();
    for (kind, bytes) in [
        (
            "docx",
            include_bytes!("../../tests/fixtures/office-public/SampleDoc.docx").as_slice(),
        ),
        (
            "pptx",
            include_bytes!("../../tests/fixtures/office-public/SampleShow.pptx").as_slice(),
        ),
        (
            "xlsx",
            include_bytes!("../../tests/fixtures/office-public/WithVariousData.xlsx").as_slice(),
        ),
    ] {
        let name = format!("sample.{kind}");
        let (clean, report) = office::rebuild(&name, bytes, &BTreeMap::new()).unwrap();
        let node = report
            .inventory
            .iter()
            .find(|x| {
                x.location.contains("}t[")
                    && x.location.ends_with("/text")
                    && x.value.as_ref().is_some_and(|s| !s.trim().is_empty())
            })
            .unwrap();
        let edit = office::Edit {
            expected_sha256: sha256(node.value.as_ref().unwrap().as_bytes()),
            value: "pii@sample.org".into(),
        };
        let planted = office::rebuild(
            &name,
            &clean,
            &BTreeMap::from([(node.location.clone(), edit)]),
        )
        .unwrap()
        .0;
        fs::write(input.join(name), planted).unwrap();
    }
    let plan = preview(&[input], &output, Default::default(), &[]).unwrap();
    assert_eq!(plan.preview.files_scanned, 3, "{:?}", plan.preview.warnings);
    assert_eq!(run(plan).files_processed, 3);
    for entry in fs::read_dir(output).unwrap() {
        let path = entry.unwrap().path();
        let data = fs::read(&path).unwrap();
        let report = office::inspect(path.file_name().unwrap().to_str().unwrap(), &data).unwrap();
        assert!(report.text().contains("[EMAIL_001]"));
        let mut archive = zip::ZipArchive::new(Cursor::new(data)).unwrap();
        for index in 0..archive.len() {
            let mut part = archive.by_index(index).unwrap();
            let mut bytes = vec![];
            part.read_to_end(&mut bytes).unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("pii@sample.org"));
            assert!(!part.name().starts_with("docProps/"));
        }
    }
}

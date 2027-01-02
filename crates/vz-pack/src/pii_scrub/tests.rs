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

fn anonymous() -> PiiScrubPolicy {
    PiiScrubPolicy {
        neutralize_filenames: true,
        ..Default::default()
    }
}

fn run(plan: Prepared) -> ScrubProvenanceReceipt {
    let receipt = plan.run("test".into(), &AtomicBool::new(false), &mut |_| {});
    assert_eq!(receipt.status, "done", "{receipt:?}");
    assert!(receipt.zero_leak_readback_passed);
    assert_eq!(receipt.remaining_leaks_count, 0);
    receipt
}

#[test]
fn pii_scrub_ai_guide_omits_paths_and_validates_json() {
    let (dir, input, output) = fixture();
    let home = dir.path().canonicalize().unwrap();
    let source = input.join("SourceCanary@example.invalid.csv");
    let output = output.join("OutputCanary");
    fs::write(&source, "private-content-marker,private@example.invalid").unwrap();
    let sources = [source];
    handoff::prepare(&home).unwrap();
    let guide = fs::read_to_string(home.join(".vectoraiz/WORK_WITH_MY_AI.md")).unwrap();
    for canary in [
        "SourceCanary",
        "OutputCanary",
        home.to_str().unwrap(),
        "cli_path",
    ] {
        assert!(!guide.contains(canary));
    }
    assert!(guide.contains("~/.vectoraiz/control.sock"));
    assert!(!guide.contains("private-content-marker"));
    assert!(!guide.contains("private@example.invalid"));
    let mut config = serde_json::json!({
        "selected_sources": sources,
        "output_folder": output,
        "policy": PiiScrubPolicy::default(),
    });
    let text = config.to_string();
    let path = home.join(".vectoraiz/ai-config.json");
    fs::write(&path, &text).unwrap();
    for pasted in [None, Some(text.as_str())] {
        let loaded = serde_json::to_value(handoff::load(&home, pasted).unwrap()).unwrap();
        assert_eq!(loaded["config"], config);
    }
    config["policy"]["mode"] = serde_json::json!("unknown");
    assert!(handoff::load(&home, Some(&config.to_string())).is_err());
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&sources[0], &path).unwrap();
    assert!(handoff::load(&home, None).is_err());
}

#[test]
fn pii_scrub_detector_prefilter_boundaries() {
    let mut detector = Detector::new(&PiiScrubPolicy {
        mode: Mode::CategoryTags,
        ..Default::default()
    })
    .unwrap();
    for (input, expected) in [
        ("::", "[IP]"),
        ("a:b::c", "[IP]"),
        ("élise@exemple.fr", "[EMAIL]"),
        ("name=alice", "name=[PERSON]"),
        ("city: madrid", "city: [ADDRESS]"),
        ("thanks\nÉva Öster", "thanks\n[PERSON]"),
        ("Dr. Éva Öster", "Dr. [PERSON]"),
        ("Via Roma 4, 00100 Roma", "[ADDRESS]"),
        ("calle mayor 4", "[ADDRESS]"),
        ("kerkstraat 4, 1234 ab amsterdam", "[ADDRESS]"),
        ("4 main street, springfield, il 62701", "[ADDRESS]"),
        ("１２３４５６７８９", "１２３４５６７８９"),
        ("[EMAIL] [PERSON_001]", "[EMAIL] [PERSON_001]"),
    ] {
        assert_eq!(
            detector.replace(input, None, false, |_, _, _| {}),
            expected,
            "{input}"
        );
    }
    assert_eq!(
        detector.replace("[EMAIL]", Some(detect::PERSON), false, |_, _, _| {}),
        "[EMAIL]"
    );
    detector.begin_discovery();
    for value in ["Éva Öster", "éva.öster@example.org", "name=alice"] {
        detector.replace(value, None, false, |_, _, _| {});
    }
    detector.finish_source(true);
    detector.prepare_matcher().unwrap();
    assert!(detector.matches("Éva Öster"));
    assert!(detector.matches("alice"));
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
        "Nina [TERM], [TERM], [TERM]_wh2, X[TERM], [TERM]"
    );
    assert_eq!(replace("GB82 WEST 1234 5698 7654 32"), "[IBAN]");
    assert_eq!(replace("GB83WEST12345698765432"), "GB83WEST12345698765432");
    assert_eq!(replace("GB82 WEST 1234 5698 7654 32 paid"), "[IBAN] paid");
    assert_eq!(replace("Name: Nina Ricci and Jane"), "Name: Nina [PERSON]");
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
fn pii_scrub_handoff_effective_actions_and_key_precedence() {
    let (dir, input, output) = fixture();
    fs::write(
        input.join("contacts.csv"),
        "Email,Private\nalice@example.invalid,bob@example.invalid\n",
    )
    .unwrap();
    let config = handoff::Config {
        selected_sources: vec![input],
        output_folder: output.clone(),
        policy: PiiScrubPolicy {
            column_actions: BTreeMap::from([
                ("Email".into(), Action::Keep),
                ("Private".into(), Action::Drop),
            ]),
            ..Default::default()
        },
    };
    let loaded = handoff::load(dir.path(), Some(&serde_json::to_string(&config).unwrap())).unwrap();
    let mut config: handoff::Config =
        serde_json::from_value(serde_json::to_value(loaded).unwrap()["config"].clone()).unwrap();
    let prepare = |policy| preview(&config.selected_sources, &output, policy, &[]).unwrap();
    let plan = prepare(config.policy.clone());
    let columns = &plan.preview.detected_columns;
    assert_eq!(
        (columns[0].action, columns[1].action),
        (Action::Keep, Action::Drop)
    );
    config
        .policy
        .column_actions
        .insert(columns[0].column_key.clone(), Action::Replace);
    config
        .policy
        .column_actions
        .insert(columns[1].column_key.clone(), Action::Keep);
    let receipt = run(plan);
    assert_eq!(
        (receipt.kept_columns_count, receipt.columns_dropped_count),
        (1, 1)
    );
    let file = output.join("contacts-cleaned.csv");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "Email\nalice@example.invalid\n"
    );
    fs::remove_dir_all(&output).unwrap();
    let plan = prepare(config.policy);
    let columns = &plan.preview.detected_columns;
    assert_eq!(
        (columns[0].action, columns[1].action),
        (Action::Replace, Action::Keep)
    );
    let receipt = run(plan);
    assert_eq!(
        (receipt.kept_columns_count, receipt.columns_dropped_count),
        (1, 0)
    );
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        "Email,Private\n[EMAIL_001],bob@example.invalid\n"
    );
}

#[test]
fn pii_scrub_preview_keys_exclude_kept_and_dropped_names_from_discovery() {
    let (_dir, input, output) = fixture();
    let mut roots = vec![];
    for (folder, person) in [("one", "Alice Example"), ("two", "David Example")] {
        let root = input.join(folder);
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("contacts.csv"),
            format!("Name,Value\n{person},1\n"),
        )
        .unwrap();
        roots.push(root);
    }
    let memo = input.join("memo.txt");
    let text = "Alice Example and David Example";
    fs::write(&memo, text).unwrap();
    roots.push(memo);
    let mut policy = PiiScrubPolicy::default();
    let original = preview(&roots, &output, policy.clone(), &[]).unwrap();
    let keys: Vec<_> = original
        .preview
        .detected_columns
        .iter()
        .filter(|col| col.name == "Name")
        .map(|col| col.column_key.clone())
        .collect();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);
    policy.column_actions = BTreeMap::from([
        (keys[0].clone(), Action::Keep),
        (keys[1].clone(), Action::Drop),
    ]);
    let plan = preview(&roots, &output, policy, &[]).unwrap();
    assert_eq!(plan.preview.detected_columns[0].action, Action::Keep);
    assert_eq!(plan.preview.detected_columns[2].action, Action::Drop);
    assert!(plan.preview.sample_diffs.is_empty());
    let receipt = run(plan);
    assert_eq!(
        (receipt.kept_columns_count, receipt.columns_dropped_count),
        (1, 1)
    );
    assert_eq!(
        fs::read_to_string(output.join("contacts-cleaned.csv")).unwrap(),
        "Name,Value\nAlice Example,1\n"
    );
    assert_eq!(
        fs::read_to_string(output.join("contacts-2-cleaned.csv")).unwrap(),
        "Value\n1\n"
    );
    assert_eq!(
        fs::read_to_string(output.join("memo-cleaned.txt")).unwrap(),
        text
    );
}

#[test]
fn pii_scrub_relational_csv_text_and_receipt() {
    let (_dir, input, output) = fixture();
    let raw = "drop,Name,Email,keep,details\nsecret,Jane Doe,jane@sample.org,keep@sample.org,\"maria_wh2, quoted\"\nsecret,Jane Doe,JANE@sample.org,keep@sample.org,ok\n";
    fs::write(input.join("customer.csv"), raw).unwrap();
    fs::write(input.join("memo.txt"), "Jane: jane@sample.org maria_wh2").unwrap();
    let policy = PiiScrubPolicy {
        neutralize_filenames: true,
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
    assert_eq!(receipt.allowlist_terms_count, Some(0));
    let mut legacy = serde_json::to_value(&receipt).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("allowlist_terms_count");
    let legacy: ScrubProvenanceReceipt = serde_json::from_value(legacy).unwrap();
    assert_eq!(legacy.allowlist_terms_count, None);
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
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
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
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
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
        neutralize_filenames: true,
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
        fs::write(input.join(&name), planted).unwrap();
        let preview = file_preview(
            &input,
            std::slice::from_ref(&input),
            &[],
            Some(&input.join(name)),
            None,
            None,
            0,
            100,
        );
        assert_eq!(
            preview["kind"],
            if kind == "xlsx" { "table" } else { "text" },
            "{kind}"
        );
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

const PHONE_CASES: &[(&str, &str)] = &[
    ("Tel: 030-12-12-1234", "Tel: [PHONE]"),
    ("Tel: 22-12-1234", "Tel: [PHONE]"),
    ("phone 01-02-1234 56", "phone [PHONE]"),
    ("+49 30 12-12-1234", "[PHONE]"),
    ("030-12-12-1234", "[PHONE]"),
    ("Tel: 030/12-12-1234", "Tel: [PHONE]"),
    ("030 12-12-1234", "[PHONE]"),
    ("030 901820 030/12-12-1234", "[PHONE] [PHONE]"),
    // The first phone absorbs the trailing 030, but the date and time stay separate.
    ("030 901820 030/2024-12-12", "[PHONE]/2024-12-12"),
    (
        "030 901820 030/12-12-1234 10:30",
        "[PHONE]/12-12-1234 10:30",
    ),
    ("Tel: 030 901820 030/12-12-1234", "Tel: [PHONE] [PHONE]"),
    ("Tel: 030-12-12-1234 030 12-12-1234", "Tel: [PHONE] [PHONE]"),
    ("030-12-12-1234 030/12-12-1234", "[PHONE] [PHONE]"),
    ("2024-05-01 06-12345678", "2024-05-01 [PHONE]"),
    ("2024-05-01 0171 1234567", "2024-05-01 [PHONE]"),
    ("12.05.2024 0171 1234567", "12.05.2024 [PHONE]"),
    ("2024-05-01 020 7946 0958", "2024-05-01 [PHONE]"),
    ("2024-05-01 (415) 555-0182", "2024-05-01 [PHONE]"),
    ("2024-05-01 3 items", "2024-05-01 3 items"),
    ("+44 20 7946 0958 2024-05-01", "[PHONE] 2024-05-01"),
    ("2024/07911 123456", "2024/[PHONE]"),
    ("+44 20 7946 0958/07911 123456", "[PHONE]/[PHONE]"),
    ("+49 30 901820 0171/1234567", "[PHONE] [PHONE]"),
    ("Tel: 030 901820 0171/1234567", "Tel: [PHONE] [PHONE]"),
    ("Tel: 030/901820 0171/1234567", "Tel: [PHONE] [PHONE]"),
    ("(030) 901820 0171/1234567", "[PHONE] [PHONE]"),
    ("+32 2 555 12 12 0475/123456", "[PHONE] [PHONE]"),
    ("030 901820 0171/1234567", "[PHONE] [PHONE]"),
    ("0171/1234567 0171/7654321", "[PHONE] [PHONE]"),
    ("030/12345678", "[PHONE]"),
    ("0171/1234567", "[PHONE]"),
    ("089/1234567", "[PHONE]"),
    ("0221/9876543", "[PHONE]"),
    ("030/123456", "[PHONE]"),
    ("0664/1234567", "[PHONE]"),
    ("Tel: 030/12345678", "Tel: [PHONE]"),
    ("Telefon: 030/12345678", "Telefon: [PHONE]"),
    ("+49 30/12345678", "[PHONE]"),
    (
        "Rückruf unter 030/12345678 erbeten",
        "Rückruf unter [PHONE] erbeten",
    ),
    ("0475/123456", "[PHONE]"),
    ("06/12345678", "[PHONE]"),
    ("0031/612345678", "[PHONE]"),
    ("415/5550182", "[PHONE]"),
    ("12/07911 123456", "12/[PHONE]"),
    ("415-555-0182 410-555-0199", "[PHONE] [PHONE]"),
    ("415 555 0182 410 555 0199", "[PHONE] [PHONE]"),
    ("415.555.0182 410.555.0199", "[PHONE] [PHONE]"),
    ("415-555-0182-410-555-0199", "[PHONE]-[PHONE]"),
    ("0475/12.24.56", "[PHONE]"),
    ("0486/05.17.93", "[PHONE]"),
    ("0475.12.24.56", "[PHONE]"),
    ("0475-12-24-56", "[PHONE]"),
    ("0512-12-24-56", "[PHONE]"),
    ("0800-10-20-30", "[PHONE]"),
    ("0900-1-2-3456", "[PHONE]"),
    ("GSM 0486/05.17.93", "GSM [PHONE]"),
    ("0475/12.24.56 of 0486/05.17.93", "[PHONE] of [PHONE]"),
    ("415 555 0182/05.01.2024", "[PHONE]/05.01.2024"),
    ("020 7946 0958/12/27", "[PHONE]/12/27"),
    ("415-555-0182/06.12.34.56.78", "[PHONE]/[PHONE]"),
    ("Tel: 555-0182 4111 1111 1111 1111", "Tel: [PHONE] [CARD]"),
    ("06.12.34.56.78/0031 6 12345678", "[PHONE]/[PHONE]"),
    ("Tel: 089 1234 5678 07911 123456", "Tel: [PHONE] [PHONE]"),
    ("4111.1111.1111.1111", "[CARD]"),
    ("Card: 4111 1111 1111 1111", "Card: [CARD]"),
];

#[test]
fn pii_scrub_phone_detection_and_readback() {
    let policy = PiiScrubPolicy {
        neutralize_filenames: true,
        mode: Mode::CategoryTags,
        ..Default::default()
    };
    let mut detector = Detector::new(&policy).unwrap();
    for &(input, expected) in PHONE_CASES {
        let actual = detector.replace(input, None, false, |_, _, _| {});
        assert_eq!(actual, expected, "{input}");
        assert_eq!(detector.matches(input), input != expected, "{input}");
        assert!(!detector.matches(expected), "{expected}");
    }
    let (_dir, input, output) = fixture();
    let (original, expected): (Vec<_>, Vec<_>) = PHONE_CASES.iter().copied().unzip();
    fs::write(input.join("numbers.txt"), original.join("\n")).unwrap();
    run(preview(&[input], &output, policy, &[]).unwrap());
    assert_eq!(
        fs::read_to_string(output.join("dataset-000001.txt")).unwrap(),
        expected.join("\n")
    );
}

#[test]
fn pii_scrub_adjacent_numbers_and_boundaries() {
    let mut detector = Detector::new(&PiiScrubPolicy {
        mode: Mode::CategoryTags,
        ..Default::default()
    })
    .unwrap();
    let mut replace = |s: &str| detector.replace(s, None, false, |_, _, _| {});
    for (input, expected) in [
        ("4111 1111 1111 1111 12/27", "[CARD] 12/27"),
        ("4111111111111111 12/27", "[CARD] 12/27"),
        ("4111-1111-1111-1111 123", "[CARD] 123"),
        ("Invoice 88231 4111 1111 1111 1111", "Invoice 88231 [CARD]"),
        ("415-555-0182/415-555-0199", "[PHONE]/[PHONE]"),
        ("020 7946 0958/07911 123456", "[PHONE]/[PHONE]"),
        ("415.555.0182/415.555.0199", "[PHONE]/[PHONE]"),
        ("415-555-0182-415-555-0199", "[PHONE]-[PHONE]"),
        ("020 7946 0958 12345", "[PHONE] 12345"),
        ("Tel: 415 555 0182 2024-05-01", "Tel: [PHONE] 2024-05-01"),
        ("020 7946 0958 2024-05-01", "[PHONE] 2024-05-01"),
        (
            "Mobile: 07911 123456 2024-05-01 10:30",
            "Mobile: [PHONE] 2024-05-01 10:30",
        ),
        ("415 555 0182 100 200", "[PHONE] 100 200"),
        ("Tel: 415 555 0182 12 34 56", "Tel: [PHONE] 12 34 56"),
        ("415 555 0182 2024", "[PHONE] 2024"),
        ("415 555 0182/415 555 0182", "[PHONE]/[PHONE]"),
        ("415.555.0182 412.555.0199", "[PHONE] [PHONE]"),
        ("415 555 0182 412 555 0199", "[PHONE] [PHONE]"),
        ("415-555-0182 412-555-0199", "[PHONE] [PHONE]"),
        ("415-555-0182-412-555-0199", "[PHONE]-[PHONE]"),
        ("415 555 0182 415 555 0199", "[PHONE] [PHONE]"),
        ("020 7946 0958 415 555 0199", "[PHONE] [PHONE]"),
        ("415.555.0182 415.555.0199", "[PHONE] [PHONE]"),
        ("06.12.34.56.78 07.12.34.56.78", "[PHONE] [PHONE]"),
        ("Phone: 415.555.0182 4.5 stars", "Phone: [PHONE] 4.5 stars"),
        ("Tel: 01.23.45.67.89 2.5", "Tel: [PHONE] 2.5"),
        ("+1 415.555.0182 2.5", "[PHONE] 2.5"),
        ("Price 19.99 415.555.0182", "Price 19.99 [PHONE]"),
        ("0475/12.34.56", "[PHONE]"),
        ("0612.34.56.78", "[PHONE]"),
        ("Tel 0171.12.34.56", "Tel [PHONE]"),
        ("Tel: 12-34-5678", "Tel: [PHONE]"),
        ("phone 1/23/4567", "phone [PHONE]"),
        ("0033 1 23 45 67 89", "[PHONE]"),
        ("020 7946 0958 020 7946 0959", "[PHONE] [PHONE]"),
        ("Tel: 415 555 0182 415 555 0199", "Tel: [PHONE] [PHONE]"),
        (
            "phone 06 12 34 56 78 06 98 76 54 32",
            "phone [PHONE] [PHONE]",
        ),
        ("0031 6 12345678", "[PHONE]"),
        ("0031 6 12345678 0031 6 87654321", "[PHONE] [PHONE]"),
        ("Tel 415-555-0182 2024-05-01", "Tel [PHONE] 2024-05-01"),
        ("06 12 34 56 78 06 98 76 54 32", "[PHONE] [PHONE]"),
        ("Ref QR45 NL91ABNA0417164300", "Ref QR45 [IBAN]"),
        ("card4111111111111111", "card[CARD]"),
        ("tel4155550182", "tel[PHONE]"),
        ("user@example.xn--p1ai", "[EMAIL]"),
        ("Name: Jane2 Doe", "Name: [PERSON]"),
        ("44 1234 5678 9012", "[PHONE]"),
    ] {
        assert_eq!(replace(input), expected, "{input}");
    }
    for input in [
        "2024-05-01",
        "2024-05-01 10:30:00",
        "05/01/2024 10:30",
        "05.01.2024 10:30",
        "0012345",
        "Order 0012345678",
        "SKU 00123456 qty 2",
        "id 000123456789",
        "0000000",
        "15-01-2024 09:05",
        "31/12/2024 23:59:59",
        "2024.05.01 10:30",
        "2024/5/1",
        "2023 2024 2025",
        "100 200 300",
        "GPS 52.3702 4.8952",
        "GPS 52.3702 4.89521",
        "Sales 120 450 980 units",
        "ISBN 978-3-16-148410-0",
        "1700000000",
        "3.1415926535",
        "-122.4194155",
        "12345678.90",
        "1 234 567",
        "std::io::Read",
        "a::b",
        "4111 1111 1111 1112",
        "123456783",
    ] {
        assert_eq!(replace(input), input, "{input}");
    }
    for (header, raw) in [
        ("card number", "4111111111111112"),
        ("iban", "invalid"),
        ("phone", "bad"),
        ("email", "not an address"),
    ] {
        assert_ne!(
            detector.replace(raw, detect::column_hint(header), false, |_, _, _| {}),
            raw
        );
    }
}

#[test]
fn pii_scrub_nfc_overlaps_and_allowlist_boundaries() {
    let policy = PiiScrubPolicy {
        mode: Mode::CategoryTags,
        blocklist_terms: ["José", "Mary Jane", "Jane Smith", "Nina Ricci"]
            .map(String::from)
            .to_vec(),
        allowlist_terms: vec!["Nina".into()],
        ..Default::default()
    };
    let mut detector = Detector::new(&policy).unwrap();
    assert_eq!(
        detector.replace(
            "Jose\u{301} Mary Jane Smith Nina Ricci",
            None,
            false,
            |_, _, _| {}
        ),
        "[TERM] [TERM] [TERM]"
    );
}

#[test]
fn pii_scrub_markdown_and_mail_display_names() {
    let (_dir, input, output) = fixture();
    fs::write(
        input.join("a.md"),
        "jane&#64;example.org jane&#x40;example.org jane&commat;example&period;org",
    )
    .unwrap();
    fs::write(input.join("b.eml"),"From: Jane Doe <jane@example.org>\r\nTo: \"Doe, Jane\" <one@example.org>, =?UTF-8?Q?Marie_Dupont?= <two@example.org>\r\nCc: John Smith <three@example.org>\r\nBcc: other@example.org\r\nReply-To: Jane Doe <jane@example.org>\r\n\r\nHello").unwrap();
    let receipt = run(preview(&[input], &output, anonymous(), &[]).unwrap());
    assert!(!receipt.office_metadata_stripped);
    assert_eq!(receipt.tokens_replaced_by_kind["PERSON"], 5);
    assert_eq!(receipt.tokens_replaced_by_kind["EMAIL"], 9);
    assert_eq!(
        fs::read_to_string(output.join("dataset-000001.md")).unwrap(),
        "[EMAIL_001] [EMAIL_001] [EMAIL_001]"
    );
    let mail = fs::read_to_string(output.join("dataset-000002.eml")).unwrap();
    for raw in [
        "Jane",
        "Doe",
        "Marie",
        "Dupont",
        "John",
        "Smith",
        "example.org",
    ] {
        assert!(!mail.contains(raw));
    }
}

#[test]
fn pii_scrub_delimiters_and_column_keys() {
    let (_dir, input, output) = fixture();
    for (file, sep) in [("a.csv", ';'), ("b.csv", '\t'), ("c.csv", ',')] {
        fs::write(
            input.join(file),
            format!("Name{sep}total\nJane Doe{sep}12\n"),
        )
        .unwrap();
    }
    fs::write(input.join("d.csv"), "Name,amount;postal\nX,1;2\n").unwrap();
    let plan = preview(&[input], &output, Default::default(), &[]).unwrap();
    assert_eq!(plan.preview.files_skipped, 1);
    assert!(plan
        .preview
        .warnings
        .iter()
        .any(|w| w.contains("ambiguous")));
    assert_eq!(plan.preview.detected_columns.len(), 6);
    for (i, diff) in plan.preview.sample_diffs.iter().enumerate() {
        assert_eq!(
            diff.column_key.as_ref(),
            Some(&plan.preview.detected_columns[i * 2].column_key)
        );
    }
    assert_eq!(run(plan).files_processed, 3);
}

#[test]
fn pii_scrub_failed_readback_allows_retry() {
    let (_dir, input, output) = fixture();
    fs::write(input.join("a.csv"), "details\nmaria4155550182\n").unwrap();
    let policy = PiiScrubPolicy {
        blocklist_terms: vec!["maria".into()],
        ..Default::default()
    };
    let prepare = || preview(std::slice::from_ref(&input), &output, policy.clone(), &[]).unwrap();
    let mut phases = vec![];
    let result = prepare().run("job".into(), &AtomicBool::new(false), &mut |p| {
        phases.push(p.phase)
    });
    assert_eq!(result.status, "failed");
    assert!(result.remaining_leaks_count > 0);
    assert_eq!(phases.last(), Some(&"failed"));
    assert!(!output.exists());
    fs::write(input.join("a.csv"), "details\nmaria\n").unwrap();
    run(prepare());
}

#[test]
fn pii_scrub_rollback_preserves_replacements() {
    for case in ["temp", "modified", "directory", "cancel"] {
        let (_dir, input, output) = fixture();
        fs::create_dir(&output).unwrap();
        fs::write(output.join(".DS_Store"), "metadata").unwrap();
        fs::write(input.join("a.txt"), "first").unwrap();
        fs::write(input.join("b.txt"), "second").unwrap();
        let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
        let cancel = AtomicBool::new(false);
        let target = output.join("dataset-000001.txt");
        let mut foreign = target.clone();
        let result = plan.run("job".into(), &cancel, &mut |event| {
            if event.phase != "publishing" {
                return;
            }
            match (case, event.files_done) {
                ("temp" | "modified", 0) => {
                    foreign = fs::read_dir(&output)
                        .unwrap()
                        .map(|e| e.unwrap().path())
                        .find(|p| {
                            p.file_name()
                                .unwrap()
                                .to_string_lossy()
                                .starts_with(".scrub-")
                        })
                        .unwrap();
                    if case == "temp" {
                        fs::remove_file(&foreign).unwrap();
                    }
                    fs::write(&foreign, "unrelated").unwrap();
                }
                ("directory", 1) => {
                    fs::rename(&output, output.with_extension("old")).unwrap();
                    fs::create_dir(&output).unwrap();
                    fs::write(&target, "unrelated").unwrap();
                }
                ("cancel", 1) => {
                    fs::remove_file(&target).unwrap();
                    fs::write(&target, "unrelated").unwrap();
                    cancel.store(true, Ordering::Release);
                }
                _ => {}
            }
        });
        assert_eq!(
            result.status,
            if case == "cancel" {
                "cancelled"
            } else {
                "failed"
            }
        );
        assert_eq!(fs::read_to_string(foreign).unwrap(), "unrelated");
        assert!(!output.join("dataset-000002.txt").exists());
        if case == "directory" {
            assert_eq!(
                fs::read_dir(output.with_extension("old")).unwrap().count(),
                1
            );
        }
    }
}

#[test]
fn pii_scrub_exports_many_staged_files() {
    let (_dir, input, output) = fixture();
    for i in 0..80 {
        fs::write(input.join(format!("{i}.txt")), "Name: Jane Doe").unwrap();
    }
    let receipt = run(preview(&[input], &output, Default::default(), &[]).unwrap());
    assert_eq!(receipt.files_processed, 80);
    assert_eq!(fs::read_dir(output).unwrap().count(), 80);
}

#[test]
fn pii_scrub_streaming_parquet_round_trip_and_refusals() {
    use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
    use parquet::arrow::{arrow_reader::ParquetRecordBatchReaderBuilder, ArrowWriter};
    use std::{io::Write, sync::Arc};

    let (_dir, input, output) = fixture();
    let path = input.join("records.parquet");
    let write = |file: &mut fs::File, batch: &RecordBatch| {
        let mut writer = ArrowWriter::try_new(file, batch.schema(), None).unwrap();
        writer.write(batch).unwrap();
        writer.close().unwrap();
    };
    // Only the second batch contains a card number in an unhinted numeric column.
    let mut values = vec![42; 1024];
    values.push(4111111111111111);
    let batch = RecordBatch::try_from_iter(vec![
        (
            "drop",
            Arc::new(Int64Array::from(vec![1; 1025])) as ArrayRef,
        ),
        ("reference", Arc::new(Int64Array::from(values))),
    ])
    .unwrap();
    write(&mut fs::File::create(&path).unwrap(), &batch);
    let policy = PiiScrubPolicy {
        mode: Mode::CategoryTags,
        column_actions: BTreeMap::from([("drop".into(), Action::Drop)]),
        ..anonymous()
    };
    let plan = preview(&[input], &output, policy, &[]).unwrap();
    let source = &plan.scope.sources[0];
    let cancel = AtomicBool::new(false);
    let mut detector = Detector::new(&plan.policy).unwrap();
    let mut staged = tempfile::tempfile().unwrap();
    let mut scrub = Pass::new(&mut detector, &plan.policy, source, &cancel, 0);
    scrub.process_source(source, &mut staged).unwrap();
    let mut receipt = plan.panic_receipt();
    let mut verify = Pass::new(&mut detector, &plan.policy, source, &cancel, 0);
    verify.verify_file(&mut staged, 0, &mut receipt).unwrap();
    assert_eq!(receipt.remaining_leaks_count, 0);

    let result = ParquetRecordBatchReaderBuilder::try_new(staged)
        .unwrap()
        .with_batch_size(1025)
        .build()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(result.num_columns(), 1);
    assert_eq!(result.schema().field(0).name(), "reference");
    let values = result
        .column(0)
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(values.value(0), "42");
    assert_eq!(values.value(1024), "[CARD]");

    let leak = RecordBatch::try_from_iter(vec![(
        "reference",
        Arc::new(StringArray::from(vec!["4111111111111111"])) as ArrayRef,
    )])
    .unwrap();
    let mut injected = tempfile::tempfile().unwrap();
    write(&mut injected, &leak);
    let mut verify = Pass::new(&mut detector, &plan.policy, source, &cancel, 0);
    assert!(verify.verify_file(&mut injected, 0, &mut receipt).is_err());
    assert_eq!(receipt.remaining_leaks_count, 1);
    assert_eq!(
        receipt.error.as_deref(),
        Some("readback_failed: dataset-000001, column 1")
    );

    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"changed")
        .unwrap();
    let mut scrub = Pass::new(&mut detector, &plan.policy, source, &cancel, 0);
    let mut output = Vec::new();
    let error = scrub.process_source(source, &mut output).unwrap_err();
    assert_eq!(error.to_string(), "Source changed");
}

fn write_parquet_rows(path: &Path, rows: usize) {
    write_parquet_column(path, "value", rows);
}

fn write_parquet_column(path: &Path, name: &str, rows: usize) {
    use arrow_array::{ArrayRef, Int64Array, RecordBatch};
    use parquet::arrow::ArrowWriter;

    let values = std::sync::Arc::new(Int64Array::from(vec![42; rows])) as ArrayRef;
    let batch = RecordBatch::try_from_iter([(name, values)]).unwrap();
    let mut writer =
        ArrowWriter::try_new(fs::File::create(path).unwrap(), batch.schema(), None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
}

#[test]
fn pii_scrub_parquet_refuses_rewrite_during_output() {
    struct Rewrite(Option<PathBuf>);
    impl std::io::Write for Rewrite {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if let Some(path) = self.0.take() {
                fs::write(path, b"changed")?;
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let (_dir, input, output) = fixture();
    let path = input.join("records.parquet");
    write_parquet_rows(&path, 1);
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
    let source = &plan.scope.sources[0];
    let cancel = AtomicBool::new(false);
    let mut detector = Detector::new(&plan.policy).unwrap();
    let mut pass = Pass::new(&mut detector, &plan.policy, source, &cancel, 0);
    let error = pass
        .process_source(source, Rewrite(Some(path)))
        .unwrap_err();
    assert_eq!(error.to_string(), "Source changed");
}

#[test]
fn pii_scrub_parquet_refuses_restore_during_verification_hash() {
    use std::os::unix::fs::FileExt;

    let (_dir, input, output) = fixture();
    let path = input.join("records.parquet");
    write_parquet_column(&path, &"a".repeat(64 * 1024), 1);
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
    let source = &plan.scope.sources[0];
    let cancel = AtomicBool::new(false);
    let mut detector = Detector::new(&plan.policy).unwrap();
    let mut pass = Pass::new(&mut detector, &plan.policy, source, &cancel, 0);
    let reader = scope::HashReader {
        file: source.open().unwrap(),
        cancel: &cancel,
        hash: Default::default(),
    };
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    let mut chunks = 0;
    let error = pass
        .parquet_with_verify(source, reader, std::io::sink(), || {
            chunks += 1;
            if chunks == 1 {
                // Restore the unread footer before the next chunk so the digest still matches.
                file.write_all_at(b"FAIL", source.size - 4).unwrap();
                file.write_all_at(b"PAR1", source.size - 4).unwrap();
                file.set_modified(std::time::UNIX_EPOCH).unwrap();
            }
        })
        .unwrap_err();
    assert!(chunks > 1);
    source.verify(&sha256(&fs::read(path).unwrap())).unwrap();
    assert_eq!(error.to_string(), "Source changed");
}

#[test]
fn pii_scrub_parquet_bounds_row_groups_and_skips_corrupt_input() {
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    let (_dir, input, output) = fixture();
    write_parquet_rows(&input.join("a.parquet"), 17_000);
    fs::write(input.join("b.parquet"), b"invalid parquet").unwrap();
    let receipt = run(preview(&[input], &output, anonymous(), &[]).unwrap());
    assert_eq!(receipt.files_skipped, 1);
    let file = fs::File::open(output.join("dataset-000001.parquet")).unwrap();
    let reader = ParquetRecordBatchReaderBuilder::try_new(file).unwrap();
    assert!(reader.metadata().num_row_groups() >= 2);
    assert_eq!(reader.metadata().file_metadata().num_rows(), 17_000);
}

fn stage_clean_sibling(
    plan: &Prepared,
    cancel: &AtomicBool,
    detector: &mut Detector,
) -> job::Directory {
    let mut dir = job::Directory::open(&plan.scope.output).unwrap();
    let clean = &plan.scope.sources[0];
    let pass = Pass::new(detector, &plan.policy, clean, cancel, 0);
    let staged = dir
        .stage(0, pass, &mut Default::default(), |pass, output| {
            pass.process_source(clean, output)
        })
        .unwrap();
    assert!(staged.is_some());
    dir
}

#[test]
fn pii_scrub_parquet_disk_full_aborts_staging() {
    struct DiskFull<W>(W);
    impl<W: std::io::Write> std::io::Write for DiskFull<W> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(rustix::io::Errno::NOSPC.into())
        }
    }

    let (_dir, input, output) = fixture();
    fs::write(input.join("a.txt"), "clean").unwrap();
    write_parquet_rows(&input.join("b.parquet"), 1);
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
    let cancel = AtomicBool::new(false);
    let mut detector = Detector::new(&plan.policy).unwrap();
    let mut dir = stage_clean_sibling(&plan, &cancel, &mut detector);

    let parquet = &plan.scope.sources[1];
    let pass = Pass::new(&mut detector, &plan.policy, parquet, &cancel, 0);
    let error = dir
        .stage(1, pass, &mut Default::default(), |pass, output| {
            pass.process_source(parquet, DiskFull(output))
        })
        .err()
        .expect("disk full must abort staging");
    assert!(matches!(
        error.downcast_ref::<parquet::errors::ParquetError>(),
        Some(parquet::errors::ParquetError::External(_))
    ));
    assert_eq!(access_error(&error), "insufficient_disk_space");
    drop(dir);
    assert!(!output.exists());
}

#[test]
fn pii_scrub_parquet_metadata_disk_full_aborts_staging() {
    struct FailOnMetadata {
        file: fs::File,
        name: String,
    }

    impl std::io::Write for FailOnMetadata {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes == self.name.as_bytes() {
                return Err(rustix::io::Errno::NOSPC.into());
            }
            self.file.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    let (_dir, input, output) = fixture();
    fs::write(input.join("a.txt"), "clean").unwrap();
    // A name larger than Parquet's buffer reaches the sink in a single Thrift write.
    let name = "a".repeat(64 * 1024);
    write_parquet_column(&input.join("b.parquet"), &name, 1);
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
    let cancel = AtomicBool::new(false);
    let mut detector = Detector::new(&plan.policy).unwrap();
    let mut dir = stage_clean_sibling(&plan, &cancel, &mut detector);

    let parquet = &plan.scope.sources[1];
    let pass = Pass::new(&mut detector, &plan.policy, parquet, &cancel, 0);
    let error = dir
        .stage_with_output(
            1,
            pass,
            &mut Default::default(),
            |file| FailOnMetadata { file, name },
            |pass, output| {
                let error = pass.process_source(parquet, output).unwrap_err();
                assert!(matches!(
                    error.downcast_ref::<parquet::errors::ParquetError>(),
                    Some(parquet::errors::ParquetError::External(_))
                ));
                assert_eq!(error.root_cause().to_string(), "transport error");
                assert!(scope::find_io_error(&error).is_none());
                Err(error)
            },
        )
        .err()
        .expect("metadata disk full must abort staging");
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .raw_os_error(),
        Some(rustix::io::Errno::NOSPC.raw_os_error())
    );
    assert_eq!(access_error(&error), "insufficient_disk_space");
    drop(dir);
    assert!(!output.exists());
}

#[test]
fn pii_scrub_numeric_parquet_keeps_measurements_and_nulls() {
    use arrow_array::{
        Array, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray, UInt64Array,
    };
    use arrow_schema::DataType;
    use parquet::arrow::{arrow_reader::ParquetRecordBatchReaderBuilder, ArrowWriter};
    use std::sync::Arc;
    let (_dir, input, output) = fixture();
    let batch = RecordBatch::try_from_iter(vec![
        (
            "SSN",
            Arc::new(Int32Array::from(vec![Some(123456789), None])) as arrow_array::ArrayRef,
        ),
        (
            "BSN",
            Arc::new(Int32Array::from(vec![Some(123456782), None])),
        ),
        (
            "phone",
            Arc::new(Int64Array::from(vec![Some(4155550182), None])),
        ),
        (
            "card number",
            Arc::new(UInt64Array::from(vec![Some(4111111111111111), None])),
        ),
        (
            "reference",
            Arc::new(Int64Array::from(vec![Some(4111111111111111), None])),
        ),
        (
            "mobile",
            Arc::new(Float64Array::from(vec![Some(4155550182.0), None])),
        ),
        (
            "weight",
            Arc::new(Float64Array::from(vec![
                Some("3.1415926535".parse::<f64>().unwrap()),
                None,
            ])),
        ),
        (
            "keep",
            Arc::new(Int64Array::from(vec![Some(4111111111111111), None])),
        ),
        (
            "drop",
            Arc::new(Int64Array::from(vec![Some(123456782), None])),
        ),
    ])
    .unwrap();
    let mut writer = ArrowWriter::try_new(
        fs::File::create(input.join("numbers.parquet")).unwrap(),
        batch.schema(),
        None,
    )
    .unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let table = file_preview(
        &input,
        std::slice::from_ref(&input),
        &[],
        Some(&input.join("numbers.parquet")),
        None,
        None,
        1,
        1,
    );
    assert_eq!(table["total_rows"], 2);
    assert_eq!(table["rows"][0][0], "");
    let policy = PiiScrubPolicy {
        neutralize_filenames: true,
        column_actions: BTreeMap::from([
            ("keep".into(), Action::Keep),
            ("drop".into(), Action::Drop),
        ]),
        ..Default::default()
    };
    let plan = preview(&[input], &output, policy, &[]).unwrap();
    assert_eq!(plan.preview.sample_diffs.len(), 6);
    for (i, diff) in plan.preview.sample_diffs.iter().enumerate() {
        assert_eq!(
            diff.column_key.as_ref(),
            Some(&plan.preview.detected_columns[i].column_key)
        );
    }
    assert_eq!(run(plan).columns_dropped_count, 1);
    let file = fs::File::open(output.join("dataset-000001.parquet")).unwrap();
    let result = ParquetRecordBatchReaderBuilder::try_new(file)
        .unwrap()
        .build()
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(result.num_columns(), 8);
    for (i, tag) in ["ID", "ID", "PHONE", "CARD", "CARD", "PHONE"]
        .iter()
        .enumerate()
    {
        let column = result
            .column(i)
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert!(column.value(0).starts_with(&format!("[{tag}_")));
        assert!(column.is_null(1));
    }
    assert_eq!(result.column(6).data_type(), &DataType::Float64);
    assert_eq!(result.column(7).data_type(), &DataType::Int64);
    assert_eq!(
        result
            .column(7)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap()
            .value(0),
        4111111111111111
    );
}

#[test]
fn pii_scrub_xlsx_first_column_drop_skips_single_sheet() {
    let (_dir, input, output) = fixture();
    fs::write(
        input.join("single.xlsx"),
        include_bytes!("../../tests/fixtures/office-public/57362.xlsx"),
    )
    .unwrap();
    let prepare = |policy| preview(std::slice::from_ref(&input), &output, policy, &[]).unwrap();
    let initial = prepare(Default::default());
    assert_eq!(initial.preview.detected_columns[0].name, "Column1");
    let key = initial.preview.detected_columns[0].column_key.clone();
    let plan = prepare(PiiScrubPolicy {
        column_actions: BTreeMap::from([(key, Action::Drop)]),
        ..Default::default()
    });
    assert_eq!(plan.preview.files_skipped, 1);
    assert!(plan
        .preview
        .warnings
        .iter()
        .any(|w| w.contains("column deletion is unsupported")));
    let result = plan.run("test".into(), &AtomicBool::new(false), &mut |_| {});
    assert_eq!(result.files_skipped, 1);
    assert!(!output.exists());
}

#[test]
fn pii_scrub_xlsx_column_actions_are_sheet_local() {
    let (_dir, input, output) = fixture();
    super::fixtures::xlsx(&input.join("a.xlsx"), ["Name", "Jane Doe", "John Smith"]);
    let prepare = |policy| preview(std::slice::from_ref(&input), &output, policy, &[]).unwrap();
    let plan = prepare(anonymous());
    assert_eq!(plan.preview.files_scanned, 1, "{:?}", plan.preview.warnings);
    let mut keys = Vec::new();
    for name in ["Name", "Address"] {
        let col = plan
            .preview
            .detected_columns
            .iter()
            .find(|c| c.name == name)
            .unwrap();
        assert_eq!(col.entity_counts.values().sum::<u64>(), 2);
        assert_eq!(
            plan.preview
                .sample_diffs
                .iter()
                .filter(|d| d.column_key.as_ref() == Some(&col.column_key))
                .count(),
            2
        );
        keys.push(col.column_key.clone());
    }
    assert_ne!(keys[0], keys[1]);
    let table = file_preview(
        &input,
        std::slice::from_ref(&input),
        &[],
        Some(&input.join("a.xlsx")),
        None,
        Some("Sheet3"),
        1,
        1,
    );
    assert_eq!(table["columns"], serde_json::json!(["Address"]));
    assert_eq!(table["total_rows"], 2);
    assert_eq!(table["rows"], serde_json::json!([["9 West Road"]]));
    let policy = |action| PiiScrubPolicy {
        column_actions: BTreeMap::from([(keys[0].clone(), action)]),
        ..anonymous()
    };
    let rejected = prepare(policy(Action::Drop));
    assert_eq!(rejected.preview.files_skipped, 1);
    assert!(rejected
        .preview
        .warnings
        .iter()
        .any(|w| w.contains("column deletion")));
    assert_eq!(
        rejected
            .run("test".into(), &AtomicBool::new(false), &mut |_| {})
            .status,
        "failed"
    );
    let receipt = run(prepare(policy(Action::Keep)));
    assert!(receipt.office_metadata_stripped);
    let home = output.parent().unwrap();
    cleaned_outputs::record(
        home,
        "test",
        output.clone(),
        vec![input.display().to_string()],
        &receipt,
    )
    .unwrap();
    let preview = cleaned_outputs::preview(
        home,
        "test",
        Path::new("dataset-000001.xlsx"),
        &[],
        Some(2),
        1,
        1,
    )
    .unwrap();
    assert_eq!(preview["columns"], serde_json::json!(["Address"]));
    assert_eq!(preview["rows"], serde_json::json!([["[ADDRESS_002]"]]));
    let bytes = fs::read(output.join("dataset-000001.xlsx")).unwrap();
    let text = vz_core::office::inspect("a.xlsx", &bytes).unwrap().text();
    assert!(text.contains("Jane Doe") && text.contains("John Smith"));
    assert!(!text.contains("Main Street") && !text.contains("West Road"));
    assert!(text.contains("[ADDRESS_001]"));
}

#[test]
fn pii_scrub_library_and_preview_bounds() {
    use std::os::unix::fs::symlink;
    let (dir, input, output) = fixture();
    let data = dir.path().canonicalize().unwrap().join("library");
    let index = data.join("phase0-index");
    let path = input.join("table.csv");
    let content = format!("Name;Amount\n{}", "X;1\n".repeat(301));
    fs::write(&path, &content).unwrap();
    let show = |p: &Path| {
        file_preview(
            &data,
            std::slice::from_ref(&input),
            &[],
            Some(p),
            None,
            None,
            2,
            1000,
        )
    };
    let table = show(&path);
    assert_eq!(table["total_rows"], 301);
    assert_eq!(table["rows"].as_array().unwrap().len(), 200);
    assert_eq!(table["columns"], serde_json::json!(["Name", "Amount"]));
    fs::create_dir(&output).unwrap();
    fs::write(output.join("private.txt"), "secret").unwrap();
    symlink(&output, input.join("alias")).unwrap();
    assert_eq!(show(&input.join("alias/private.txt"))["kind"], "none");
    assert_eq!(show(&input.join("../output/private.txt"))["kind"], "none");
    assert_eq!(show(&output.join("private.txt"))["kind"], "none");
    fs::write(input.join("long.txt"), "é".repeat(60_000)).unwrap();
    let text = file_preview(
        &data,
        std::slice::from_ref(&input),
        &[],
        Some(&input.join("long.txt")),
        None,
        None,
        0,
        100_000,
    );
    assert_eq!(text["text"].as_str().unwrap().chars().count(), 50_000);
    assert_eq!(text["truncated"], true);
    fs::create_dir_all(index.join("generations/abc")).unwrap();
    fs::write(data.join("index-selection.lock"), "").unwrap();
    fs::write(index.join("writer.lock"), "").unwrap();
    let db = rusqlite::Connection::open(index.join("state.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE documents(doc_id TEXT, path TEXT, size INTEGER, mtime TEXT, sha256 TEXT, generation TEXT)").unwrap();
    db.execute(
        "INSERT INTO documents VALUES('id',?1,?2,'',?3,'abc')",
        rusqlite::params![
            path.to_str().unwrap(),
            content.len(),
            sha256(content.as_bytes())
        ],
    )
    .unwrap();
    drop(db);
    let doc = vz_core::pipeline::Document {
        doc_id: "id".into(),
        path: path.to_str().unwrap().into(),
        bytes: content.len() as u64,
        sha256: sha256(content.as_bytes()),
        pages: 1,
        kind: "csv".into(),
        needs_ocr_pages: vec![],
        chunks: vec![],
    };
    fs::write(
        index.join("generations/abc/document.json"),
        serde_json::to_vec(&doc).unwrap(),
    )
    .unwrap();
    let files = library_files(&data, 0, 10).unwrap();
    assert_eq!(files["total"], 1);
    assert_eq!(files["files"][0]["name"], "table.csv");
    assert_eq!(files["files"][0]["status"], "indexed");
    assert_eq!(
        library_files(&data, 1, 1).unwrap()["files"],
        serde_json::json!([])
    );
    let indexed = || file_preview(&data, &[], &[], None, Some("id"), None, 0, 1);
    assert_eq!(indexed()["kind"], "table");
    fs::write(path, "changed").unwrap();
    assert_eq!(indexed()["kind"], "none");
}

#[test]
fn pii_scrub_readback_ignores_placeholder_and_numeric_collisions() {
    let (_dir, input, output) = fixture();
    fs::write(input.join("values.csv"),
        "email,notes,phone,status,id,zip,street number,qty,name,month\nN/A,N/A,unknown,unknown,10115,10115,12,12,May,May\n"
    ).unwrap();
    let receipt = run(preview(&[input], &output, anonymous(), &[]).unwrap());
    assert_eq!(receipt.files_processed, 1);
    let csv = fs::read_to_string(output.join("dataset-000001.csv")).unwrap();
    assert!(csv.contains(
        "[EMAIL_001],N/A,[PHONE_001],unknown,10115,[ADDRESS_001],[ADDRESS_002],12,[PERSON_001],May"
    ));
}

#[test]
fn pii_scrub_readback_checks_raw_values_even_without_a_hint() {
    let (_dir, input, output) = fixture();
    fs::write(input.join("names.csv"), "Name,Details\nJane Doe,Jane Doe\n").unwrap();
    let prepare = |policy| preview(std::slice::from_ref(&input), &output, policy, &[]).unwrap();
    let plan = prepare(anonymous());
    assert_eq!(plan.preview.sample_diffs[1].after, "[PERSON_001]");
    run(plan);
    assert_eq!(
        fs::read_to_string(output.join("dataset-000001.csv")).unwrap(),
        "Name,Details\n[PERSON_001],[PERSON_001]\n"
    );
    fs::remove_file(output.join("dataset-000001.csv")).unwrap();
    run(prepare(PiiScrubPolicy {
        column_actions: BTreeMap::from([("Details".into(), Action::Keep)]),
        ..anonymous()
    }));
}

#[test]
fn pii_scrub_injected_staged_leak_fails_readback() {
    use std::io::{Seek, Write};
    let (_dir, input, output) = fixture();
    fs::write(input.join("names.csv"), "Name,Details\nJane Doe,Jane Doe\n").unwrap();
    let mut plan = preview(&[input], &output, anonymous(), &[]).unwrap();
    let cancel = AtomicBool::new(false);
    let mut detector = Detector::new(&plan.policy).unwrap();
    assert!(discover_entities(
        &mut detector,
        &mut plan.scope.sources,
        &plan.policy,
        &cancel
    )
    .unwrap()
    .is_empty());
    let source = &plan.scope.sources[0];
    let mut staged = tempfile::tempfile().unwrap();
    let mut scrub = Pass::new(&mut detector, &plan.policy, source, &cancel, 0);
    scrub.process_source(source, &mut staged).unwrap();
    let hints = scrub.hints;
    staged.rewind().unwrap();
    staged.set_len(0).unwrap();
    staged
        .write_all(b"Name,Details\n[PERSON_001],Jane Doe\n")
        .unwrap();
    staged.rewind().unwrap();
    let mut verify = Pass::new(&mut detector, &plan.policy, source, &cancel, 0);
    verify.hints = hints;
    let mut receipt = plan.panic_receipt();
    assert!(verify.verify_file(&mut staged, 0, &mut receipt).is_err());
    assert_eq!(receipt.remaining_leaks_count, 1);
    assert_eq!(
        receipt.error.as_deref(),
        Some("readback_failed: dataset-000001, column 2")
    );
    assert!(!serde_json::to_string(&receipt)
        .unwrap()
        .contains("Jane Doe"));
    assert!(!output.exists());
}

#[test]
fn pii_scrub_batch_excludes_kept_dropped_and_protected_values() {
    let (_dir, input, output) = fixture();
    fs::write(input.join("a.md"), "Hannah Abbott, [PERSON_001], Anna, Jo, Monday, June, May, None, unknown, N/A, Jane Doe, ÉAnna, Annabelle, Anna_2, Keep Person, Drop Person").unwrap();
    fs::write(input.join("b.csv"), "Name,Keep,Drop,Details\nHannah Abbott,Hannah Abbott,Hannah Abbott,Hannah Abbott\nAnna,Keep Person,Drop Person,Anna\nJo,,,Jo\nMonday,,,Monday\nJune,,,June\nMay,,,May\nNone,,,None\nunknown,,,unknown\nN/A,,,N/A\nJane Doe,,,Jane Doe\n").unwrap();
    let policy = PiiScrubPolicy {
        neutralize_filenames: true,
        column_actions: BTreeMap::from([
            ("Keep".into(), Action::Keep),
            ("Drop".into(), Action::Drop),
        ]),
        allowlist_terms: vec!["Jane Doe".into()],
        ..Default::default()
    };
    let plan = preview(&[input], &output, policy, &[]).unwrap();
    assert_eq!(plan.preview.datasets[0].entity_counts["PERSON"], 2);
    run(plan);
    assert_eq!(fs::read_to_string(output.join("dataset-000001.md")).unwrap(),
        "[PERSON_001], [PERSON_001], [PERSON_002], Jo, Monday, June, May, None, unknown, N/A, Jane Doe, ÉAnna, Annabelle, Anna_2, Keep Person, Drop Person");
    let csv = fs::read_to_string(output.join("dataset-000002.csv")).unwrap();
    assert!(csv.contains("Name,Keep,Details\n[PERSON_001],Hannah Abbott,[PERSON_001]"));
    assert!(!csv.contains("Drop Person"));
}

#[test]
fn pii_scrub_email_discovery_reaches_earlier_prose() {
    let (_dir, input, output) = fixture();
    fs::write(
        input.join("a.md"),
        concat!(
            "# Doppler Calibration\n",
            "Hannah Abbott met Sofia Navarro and Hendrik van der Berg.\n\n",
            "[hidden]: https://private@example.org\n",
        ),
    )
    .unwrap();
    fs::write(
        input.join("b.eml"),
        concat!(
            "From: \"Hannah Abbott\" <support@example.org>\r\n",
            "To: sofia.navarro@example.org\r\n",
            "Cc: hendrik.vdb@example.org\r\n\r\n",
            "Please ask Hannah Abbott for an update.",
        ),
    )
    .unwrap();
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
    assert_eq!(plan.preview.datasets[0].entity_counts["PERSON"], 3);
    run(plan);
    let memo = fs::read_to_string(output.join("dataset-000001.md")).unwrap();
    assert_eq!(
        memo,
        "Doppler Calibration\n[PERSON_001] met [PERSON_002] and [PERSON_003].\n"
    );
    let email = fs::read_to_string(output.join("dataset-000002.eml")).unwrap();
    assert_eq!(email.matches("[PERSON_001]").count(), 2);
    assert!(!email.contains("Hannah Abbott"));
}

#[test]
fn pii_scrub_prose_names_and_addresses() {
    let mut detector = Detector::new(&PiiScrubPolicy {
        mode: Mode::CategoryTags,
        ..Default::default()
    })
    .unwrap();
    let mut replace = |s: &str| detector.replace(s, None, false, |_, _, _| {});
    for prose in [
        "Connect via port 443.",
        "Route via channel 12.",
        "Forward via interface 2.",
        "via node 3",
        "Via port 443",
    ] {
        assert_eq!(replace(prose), prose);
    }
    for address in [
        "Via Roma 12, 00184 Roma",
        "Calle de Serrano 45, 28001 Madrid",
        "Wilhelminakade 909, 3072 AP Rotterdam, Netherlands",
        "Friedrichstrasse 112, 10117 Berlin",
        "742 Evergreen Terrace, San Francisco, CA 94107",
        "24 Rue de Rivoli, 75004 Paris",
        "26 Willow Lane, LS2 9JT",
    ] {
        assert_eq!(replace(address), "[ADDRESS]", "{address}");
    }
    for label in [
        "**Coordinator:**",
        "escalation support contact:",
        "billing contact:",
        "lead:",
        "manager:",
        "director:",
        "prepared by:",
        "signed by:",
        "schedule for:",
        "attn:",
        "attention:",
    ] {
        let input = format!("{label} __Sofia Navarro__");
        assert_eq!(replace(&input), format!("{label} __[PERSON]__"));
    }
    assert_eq!(
        replace("Dr. Samuel Okafor and Prof. Eva van der Berg."),
        "Dr. [PERSON] and Prof. [PERSON]."
    );
    assert_eq!(
        replace("Kind regards,\r\n  Hannah Abbott"),
        "Kind regards,\r\n  [PERSON]"
    );
}

#[test]
fn pii_scrub_preserves_cleaned_suffix_and_extensionless_names() {
    let (_dir, input, output) = fixture();
    for name in ["report-cleaned.md", "notes-CLEANED.TXT", "README", ".notes"] {
        fs::write(input.join(name), "Public").unwrap();
    }
    let receipt = run(preview(&[input], &output, Default::default(), &[]).unwrap());
    assert_eq!(receipt.files_processed, 4);
    for name in [
        "report-cleaned.md",
        "notes-CLEANED.TXT",
        "README-cleaned",
        ".notes-cleaned",
    ] {
        assert_eq!(fs::read_to_string(output.join(name)).unwrap(), "Public");
    }
}

#[test]
fn pii_scrub_filename_and_subfolder_tokens_match_content() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, input, output) = fixture();
    let nested = input.join("Hannah-Abbott").join("maria_wh2");
    fs::create_dir_all(&nested).unwrap();
    fs::write(input.join("Hannah_Abbott_memo.md"), "Name: Hannah Abbott").unwrap();
    fs::write(
        nested.join("maria_wh2_report.csv"),
        "Name,Code\nHannah Abbott,maria_wh2\n",
    )
    .unwrap();
    let policy = PiiScrubPolicy {
        blocklist_terms: vec!["maria".into(), "wh2".into()],
        ..Default::default()
    };
    let plan = preview(&[input], &output, policy, &[]).unwrap();
    run(plan);
    let memo = fs::read_to_string(output.join("[PERSON_001]_memo-cleaned.md")).unwrap();
    assert_eq!(memo, "Name: [PERSON_001]");
    let person = output.join("[PERSON_001]");
    let folder = person.join("[TERM_001]_[TERM_002]");
    for dir in [&person, &folder] {
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    }
    let csv = fs::read_to_string(folder.join("[TERM_001]_[TERM_002]_report-cleaned.csv")).unwrap();
    assert_eq!(csv, "Name,Code\n[PERSON_001],[TERM_001]_[TERM_002]\n");
}

#[test]
fn pii_scrub_disambiguates_collisions_across_selected_roots() {
    let (_dir, input, output) = fixture();
    let mut roots = vec![];
    for (i, name) in ["report.csv", "report.csv", "REPORT.CSV"]
        .iter()
        .enumerate()
    {
        let root = input.join(i.to_string());
        fs::create_dir(&root).unwrap();
        fs::write(root.join(name), format!("Value\n{i}\n")).unwrap();
        roots.push(root);
    }
    run(preview(&roots, &output, Default::default(), &[]).unwrap());
    for (i, name) in [
        "report-cleaned.csv",
        "report-2-cleaned.csv",
        "REPORT-3-cleaned.CSV",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(
            fs::read_to_string(output.join(name)).unwrap(),
            format!("Value\n{i}\n")
        );
    }
}

#[test]
fn pii_scrub_rejects_symlink_in_nested_output() {
    let (_dir, input, output) = fixture();
    fs::create_dir(input.join("nested")).unwrap();
    fs::write(input.join("nested/report.md"), "Public").unwrap();
    let plan = preview(
        std::slice::from_ref(&input),
        &output,
        Default::default(),
        &[],
    )
    .unwrap();
    let receipt = plan.run("test".into(), &AtomicBool::new(false), &mut |event| {
        if event.phase == "publishing" && event.files_done == 0 {
            std::os::unix::fs::symlink(&input, output.join("nested")).unwrap();
        }
    });
    assert_eq!(receipt.status, "failed");
    assert!(!input.join("report-cleaned.md").exists());
    assert!(output.join("nested").is_symlink());
    assert_eq!(fs::read_dir(output).unwrap().count(), 1);
}

#[test]
fn pii_scrub_path_readback_rejects_leaks_and_rolls_back() {
    let (_dir, input, output) = fixture();
    fs::create_dir(input.join("nested")).unwrap();
    fs::write(input.join("nested/report.md"), "Public").unwrap();
    let policy = PiiScrubPolicy {
        blocklist_terms: vec!["cleaned".into()],
        ..Default::default()
    };
    let plan = preview(&[input], &output, policy, &[]).unwrap();
    let receipt = plan.run("test".into(), &AtomicBool::new(false), &mut |_| {});
    assert_eq!(receipt.status, "failed");
    assert!(!receipt.zero_leak_readback_passed);
    assert_eq!(receipt.remaining_leaks_count, 1);
    assert!(!output.exists());
}

#[test]
fn pii_scrub_path_readback_checks_all_segments() {
    let mut detector = Detector::new(&PiiScrubPolicy {
        blocklist_terms: vec!["maria".into()],
        ..Default::default()
    })
    .unwrap();
    detector.begin_discovery();
    detector.replace("Hannah Abbott", Some(detect::PERSON), false, |_, _, _| {});
    detector.finish_source(true);
    detector.prepare_matcher().unwrap();
    for path in [
        "Hannah_Abbott/report-cleaned.md",
        "folder/maria_report-cleaned.md",
        "../report.md",
        "./report.md",
        "folder\\path/report.md",
        "a\0b.md",
        "a\nb.md",
        "/report.md",
    ] {
        assert!(names::leaks(&mut detector, path), "{path:?}");
    }
    assert!(!names::leaks(
        &mut detector,
        "[PERSON_001]/[TERM_001]_report-cleaned.md"
    ));
}

#[test]
fn pii_scrub_five_file_batch() {
    use std::io::{Cursor, Read, Write};
    let (_dir, input, output) = fixture();
    let sensor = "# Sensor spec\n100-meter highway segments at 20 Hz. Celsius and Doppler.";
    fs::write(input.join("clean_sensor_specification.md"), sensor).unwrap();
    fs::write(
        input.join("vendor_onboarding_memo.md"),
        concat!(
            "**Coordinator:** Sofia Navarro\n",
            "Thomas Lindqvist and Hendrik Van Der Berg report to Jonathan Mercer.\n",
            "Hannah Abbott is available. Doppler Calibration\n",
            "Calle de Serrano 45, 28001 Madrid\n",
            "Wilhelminakade 909, 3072 AP Rotterdam, Netherlands\n",
            "Friedrichstrasse 112, 10117 Berlin\n",
            "t.lindqvist@example.org, hendrik.vdb@example.org, j.mercer@example.org\n",
        ),
    )
    .unwrap();
    fs::write(input.join("customer_contacts_q4.csv"), concat!(
        "Name,Email,Phone,IBAN,SSN,Details\n",
        "Hannah Abbott,sofia.navarro@example.org,415-555-0182,GB82 WEST 1234 5698 7654 32,123-45-6789,Samuel Okafor\n",
    )).unwrap();
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (path, xml) in [
        (
            "[Content_Types].xml",
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
            <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
            <Default Extension="xml" ContentType="application/xml"/>
            <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
            <Override PartName="/word/comments.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.comments+xml"/>
            <Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>
        </Types>"#,
        ),
        (
            "_rels/.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
            <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/>
        </Relationships>"#,
        ),
        (
            "word/_rels/document.xml.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments" Target="comments.xml"/>
        </Relationships>"#,
        ),
        (
            "docProps/core.xml",
            r#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/">
            <dc:creator>Elena Rossi</dc:creator><cp:lastModifiedBy>Marie Laurent</cp:lastModifiedBy>
        </cp:coreProperties>"#,
        ),
        (
            "word/comments.xml",
            r#"<w:comments xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:comment w:id="0" w:author="Elena Rossi"><w:p><w:r><w:t>Private comment</w:t></w:r></w:p></w:comment></w:comments>"#,
        ),
        (
            "word/document.xml",
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Elena Rossi and Marie Laurent agreed with Hannah Abbott.</w:t></w:r></w:p></w:body></w:document>"#,
        ),
    ] {
        zip.start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
    }
    fs::write(
        input.join("partner_agreement_draft.docx"),
        zip.finish().unwrap().into_inner(),
    )
    .unwrap();
    fs::write(
        input.join("support_escalation.eml"),
        concat!(
            "From: \"Hannah Abbott\" <hannah.abbott@oxford-clinical.example>\r\n",
            "To: s.okafor@example.org\r\nSubject: Escalation\r\n\r\n",
            "Please ask Dr. Samuel Okafor to call 415-555-0182.\r\nBest,\r\nHannah Abbott\r\n",
        ),
    )
    .unwrap();
    let plan = preview(&[input], &output, Default::default(), &[]).unwrap();
    assert_eq!(plan.preview.files_scanned, 5, "{:?}", plan.preview.warnings);
    assert!(plan.preview.datasets[0].entity_counts.is_empty());
    let hannah: Vec<_> = plan
        .preview
        .sample_diffs
        .iter()
        .filter(|d| d.before == "Hannah Abbott")
        .collect();
    assert_eq!(hannah.len(), 5);
    let token = hannah[0].after.clone();
    assert!(hannah.iter().all(|d| d.after == token));
    let receipt = run(plan);
    assert_eq!(receipt.files_processed, 5);
    assert!(receipt.office_metadata_stripped);
    assert_eq!(
        fs::read_to_string(output.join("clean_sensor_specification-cleaned.md")).unwrap(),
        sensor
    );
    let memo = fs::read_to_string(output.join("vendor_onboarding_memo-cleaned.md")).unwrap();
    assert!(memo.contains("Doppler Calibration"));
    assert_eq!(memo.matches("[ADDRESS_").count(), 3);
    let csv = fs::read_to_string(output.join("customer_contacts_q4-cleaned.csv")).unwrap();
    let mail = fs::read_to_string(output.join("support_escalation-cleaned.eml")).unwrap();
    assert!(mail.contains(&format!("From: {token} <[EMAIL_")));
    assert!(mail.contains(&format!("Best,\r\n{token}")));
    let mut doc = zip::ZipArchive::new(
        fs::File::open(output.join("partner_agreement_draft-cleaned.docx")).unwrap(),
    )
    .unwrap();
    assert!(doc.by_name("docProps/core.xml").is_err());
    assert!(doc.by_name("word/comments.xml").is_err());
    let mut xml = String::new();
    for i in 0..doc.len() {
        doc.by_index(i).unwrap().read_to_string(&mut xml).unwrap();
    }
    for text in [&memo, &csv, &xml, &mail] {
        assert!(text.contains(&token));
        for raw in [
            "Hannah",
            "Abbott",
            "Sofia",
            "Navarro",
            "Thomas",
            "Lindqvist",
            "Hendrik",
            "Van Der Berg",
            "Jonathan",
            "Mercer",
            "Elena",
            "Rossi",
            "Marie",
            "Laurent",
            "Samuel",
            "Okafor",
            "Serrano",
            "Madrid",
            "Wilhelminakade",
            "Rotterdam",
            "Friedrichstrasse",
            "Berlin",
            "@example.org",
            "oxford-clinical.example",
            "415-555-0182",
            "GB82",
            "123-45-6789",
            "Private comment",
        ] {
            assert!(!text.contains(raw), "{raw} in {text}");
        }
    }
}

#[test]
fn pii_scrub_access_errors_are_actionable_and_sanitized() {
    let (_dir, input, output) = fixture();
    let denied = access_error(
        &std::io::Error::new(std::io::ErrorKind::PermissionDenied, "sensitive path").into(),
    );
    assert!(
        denied.contains("permission_denied")
            && denied.contains("System Settings > Privacy & Security > Files and Folders")
    );
    assert!(!denied.contains("sensitive path"));
    assert_eq!(
        access_error(&resolve_source(&input.join("missing"), &[]).unwrap_err()),
        "not_found"
    );
    assert_eq!(
        access_error(&resolve_source(&input, std::slice::from_ref(&input)).unwrap_err()),
        "private_storage"
    );
    let reject = |target: &Path| {
        access_error(
            &preview(
                std::slice::from_ref(&input),
                target,
                Default::default(),
                &[],
            )
            .err()
            .unwrap(),
        )
    };
    assert_eq!(reject(&input), "output_overlap");
    fs::create_dir(&output).unwrap();
    fs::write(output.join("unrelated"), "content").unwrap();
    assert_eq!(reject(&output), "output_not_empty");
    std::os::unix::fs::symlink(input.join("missing"), input.join("link")).unwrap();
    let error =
        open_preview_source(&input.join("link"), std::slice::from_ref(&input), &[]).unwrap_err();
    assert_eq!(access_error(&error), "symlink_skipped");
}

#[test]
fn pii_scrub_council_numeric_cases() {
    let mut detector = Detector::new(&PiiScrubPolicy {
        mode: Mode::CategoryTags,
        ..Default::default()
    })
    .unwrap();
    let mut replace = |value: &str| detector.replace(value, None, false, |_, _, _| {});
    for prefix in [
        "12/27 ",
        "CVV 123 ",
        "Qty 2 ",
        "1 2 3 4 5 6 ",
        "415 555 ",
        "123 45 ",
    ] {
        let input = format!("{prefix}4111 1111 1111 1111");
        assert!(replace(&input).ends_with("[CARD]"), "{input}");
    }
    for value in ["12-4111-1111-1111-1111", "(4111111111111111)"] {
        assert!(replace(value).ends_with("[CARD]"), "{value}");
    }
    for value in [
        "415.555.0182",
        "Phone: 415.555.0182",
        "Tel: 01.23.45.67.89",
        "+1 415.555.0182",
        "06-12345678",
        "Telefoon: 06-12345678",
        "020-1234567",
        "020 7946 0958",
        "07911 123456",
        "030 901820",
        "phone number: 4155550182",
        "+12345678.90",
        "(12345678.90)",
    ] {
        assert!(replace(value).ends_with("[PHONE]"), "{value}");
    }
    for label in [
        "tel",
        "telephone",
        "phone",
        "phone number",
        "mobile",
        "telefoon",
        "mobiel",
        "tél",
        "fax",
    ] {
        assert_eq!(
            replace(&format!("{label}: 12345678.90")),
            format!("{label}: [PHONE]")
        );
    }
}

#[test]
fn pii_scrub_readback_word_boundaries() {
    let mut detector = Detector::new(&Default::default()).unwrap();
    detector.begin_discovery();
    for raw in [
        "Mark", "May", "1011", "Li", "none", "-", "/", "Jane Doe", "Robert", "N/A", "NA",
        "Unknown", "null", "A",
    ] {
        detector.replace(raw, Some(detect::PERSON), false, |_, _, _| {});
    }
    detector.finish_source(true);
    detector.prepare_matcher().unwrap();
    for value in [
        "Marketing",
        "report for May",
        "May",
        "1011",
        "none",
        "N/A",
        "NA",
        "Unknown",
        "null",
        "A",
        "9101142",
        "Li",
        "Library",
        "none of the above",
        "A/B",
        "A-B",
        "Robertson",
    ] {
        assert!(!detector.matches(value), "{value}");
    }
    for value in ["Mark", "Jane Doe", "report for Robert"] {
        assert!(detector.matches(value), "{value}");
    }
}

#[test]
fn pii_scrub_escaped_markdown_and_malformed_csv() {
    let (_dir, input, output) = fixture();
    fs::write(
        input.join("a.md"),
        r"jane\@example.org ja**ne**@example.org ja[ne](https://example.org)@example.org &lt;script&gt; &amp;",
    )
    .unwrap();
    for (name, sep) in [("b.csv", ';'), ("c.csv", '\t')] {
        fs::write(input.join(name), format!("Name{sep}Amount\nJane Doe\n")).unwrap();
    }
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
    assert_eq!(plan.preview.files_skipped, 2);
    assert!(plan
        .preview
        .warnings
        .iter()
        .any(|w| w.contains("record width")));
    run(plan);
    assert_eq!(
        fs::read_to_string(output.join("dataset-000001.md")).unwrap(),
        "[EMAIL_001] [EMAIL_001] [EMAIL_001] &lt;script&gt; &amp;"
    );
}

#[test]
fn pii_scrub_streamed_preview_and_multipart_body() {
    let (_dir, input, _) = fixture();
    let show = |name: &str| {
        file_preview(
            &input,
            std::slice::from_ref(&input),
            &[],
            Some(&input.join(name)),
            None,
            None,
            0,
            200,
        )
    };
    let path = input.join("huge.txt");
    fs::write(&path, "first").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(80 * 1024 * 1024)
        .unwrap();
    assert!(show("huge.txt")["text"]
        .as_str()
        .unwrap()
        .starts_with("first"));
    fs::write(input.join("wide.csv"), format!("{}x\n", ",".repeat(9999))).unwrap();
    assert_eq!(show("wide.csv")["kind"], "none");
    fs::write(
        input.join("dense.csv"),
        format!("Name,Text\nA,{}\n", "x".repeat(90_000)),
    )
    .unwrap();
    let dense = show("dense.csv");
    assert_eq!(dense["kind"], "table");
    assert!(dense.to_string().chars().count() <= 50_000);
    fs::write(input.join("mail.eml"), "Content-Type: multipart/mixed; boundary=a\r\n\r\n--a\r\nContent-Type: text/plain\r\n\r\nHello\r\n--a\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=x\r\n\r\nPrivate\r\n--a--\r\n").unwrap();
    assert_eq!(show("mail.eml")["text"], "Hello");
}

#[test]
fn pii_scrub_preview_cancellation_and_error_codes() {
    let (_dir, input, output) = fixture();
    let cancelled = preview_cancellable(
        std::slice::from_ref(&input),
        &output,
        Default::default(),
        &[],
        &AtomicBool::new(true),
    );
    assert_eq!(access_error(&cancelled.err().unwrap()), "cancelled");
    for folder in ["a", "b"] {
        fs::create_dir(input.join(folder)).unwrap();
        fs::write(input.join(folder).join("file.txt"), "test").unwrap();
    }
    run(preview(&[input], &output, Default::default(), &[]).unwrap());
    for folder in ["a", "b"] {
        assert!(output.join(folder).join("file-cleaned.txt").is_file());
    }
    assert_eq!(
        access_error(
            &vz_core::private_fs::require_space(output.parent().unwrap(), u64::MAX).unwrap_err()
        ),
        "insufficient_disk_space"
    );
}

#[test]
fn pii_scrub_preflight_fails_before_creating_output() {
    let (_dir, input, output) = fixture();
    fs::write(input.join("names.csv"), "Name,Text\nJane Doe,ok\n").unwrap();
    let mut plan = preview(&[input], &output, Default::default(), &[]).unwrap();
    assert_eq!(
        plan.required_bytes,
        "Name,Text\n[PERSON_001],ok\n".len() as u64
    );
    plan.required_bytes = u64::MAX;
    let receipt = plan.run("test".into(), &AtomicBool::new(false), &mut |_| {});
    assert_eq!(receipt.error.as_deref(), Some("insufficient_disk_space"));
    assert!(!output.exists());
}

#[test]
fn pii_scrub_spilled_discovery_matches_memory_and_rolls_back() {
    let long = "one two three four five six seven eight nine ten eleven twelve thirteen";
    let mut memory = Detector::new(&anonymous()).unwrap();
    let mut disk = Detector::new(&anonymous()).unwrap();
    disk.set_limits(2, 2);
    for detector in [&mut memory, &mut disk] {
        let mut source = |scanned, values: &[(&str, Option<Kind>)]| {
            detector.begin_discovery();
            for &(value, hint) in values {
                detector.replace(value, hint, false, |_, _, _| {});
            }
            detector.finish_source(scanned);
        };
        source(true, &[("Hannah Abbott", None), ("Mira Stone", None)]);
        source(
            false,
            &[
                ("mstone@example.com", None),
                ("discarded", Some(detect::PERSON)),
                ("Ghost Person", None),
                ("discarded.", Some(detect::ADDRESS)),
            ],
        );
        source(
            true,
            &[
                ("habbott@example.com", None),
                ("gperson@example.com", None),
                ("Hannah", Some(detect::PERSON)),
                ("O'Neil-Smith", Some(detect::PERSON)),
                ("123 Main St.", Some(detect::ADDRESS)),
                ("!Delta", Some(detect::ADDRESS)),
                ("030/12-12-1234", Some(detect::PHONE)),
                (long, Some(detect::ADDRESS)),
                ("Renée de la Cruz", Some(detect::PERSON)),
                ("Alpha", Some(detect::PERSON)),
                ("alpha", Some(detect::ADDRESS)),
            ],
        );
        source(
            false,
            &[
                ("Hannah", Some(detect::ADDRESS)),
                ("lost", Some(detect::PERSON)),
            ],
        );
        detector.prepare_matcher().unwrap();
    }
    assert!(memory.scratch_path().is_none());
    assert!(disk.scratch_path().is_some());
    let mut replace = |value: &str| {
        let expected = memory.replace(value, None, false, |_, _, _| {});
        let actual = disk.replace(value, None, false, |_, _, _| {});
        assert_eq!(actual, expected, "{value}");
        assert!(!disk.matches(&actual), "{actual}");
        disk.check_spill().unwrap();
        actual
    };
    assert_eq!(
        replace("HANNAH ABBOTT / Hannah"),
        "[PERSON_001] / [PERSON_002]"
    );
    assert_eq!(replace("habbott@example.com"), "[EMAIL_001]");
    assert_eq!(
        replace("Mira Stone / Ghost Person / discarded / discarded. / lost"),
        "Mira Stone / Ghost Person / discarded / discarded. / lost"
    );
    assert_eq!(
        replace("O'NEIL-SMITH / 123 Main St. / !Delta"),
        "[PERSON_003] / [ADDRESS_001] / [ADDRESS_002]"
    );
    assert_eq!(replace(long), "[ADDRESS_003]");
    assert_eq!(replace("alpha"), "[PERSON_004]");
    for value in [
        "030/12-12-1234",
        "Rene\u{301}e de la Cruz",
        "_Hannah",
        "Hannah2",
        "x!Delta",
        "123 Main St.foo",
        "Hannah\u{301}",
        "Hannah Abbottson",
    ] {
        replace(value);
    }
    assert!(disk.matches("Hannah Abbott"));
    assert!(disk.matches(long));
}

#[test]
fn pii_scrub_spilled_long_originals_after_utf8_match_memory_and_readback() {
    let cases = [
        (&["Bob."][..], &["abcé Bob."][..]),
        (
            &["J. Smith Jr."],
            &[
                "Kundengespräch mit J. Smith Jr. vereinbart",
                "Termin geändert für J. Smith Jr.",
                "Besuch bestätigt: J. Smith Jr.",
            ],
        ),
        (&["Smith, J."], &["Zahlung überfällig, Smith, J. anrufen"]),
        (
            &["Bob.", "Eve."],
            &["abcé Bob.", "abc中 Eve.", "abcé Bob. abc中 Eve."],
        ),
    ];
    for (originals, cells) in cases {
        let mut memory = Detector::new(&anonymous()).unwrap();
        let mut disk = Detector::new(&anonymous()).unwrap();
        disk.set_limits(100, 1);
        for detector in [&mut memory, &mut disk] {
            detector.begin_discovery();
            // Force discovery to spill while keeping the long table specific to this case.
            for &value in std::iter::once(&"seed").chain(originals) {
                detector.replace(value, Some(detect::PERSON), false, |_, _, _| {});
            }
            detector.finish_source(true);
            detector.prepare_matcher().unwrap();
        }
        assert!(memory.scratch_path().is_none());
        assert!(disk.scratch_path().is_some());
        for &cell in cells {
            assert!(memory.matches(cell), "{cell}");
            assert!(disk.matches(cell), "{cell}");
            let expected = memory.replace(cell, None, false, |_, _, _| {});
            let actual = disk.replace(cell, None, false, |_, _, _| {});
            assert_eq!(actual, expected, "{cell}");
            assert!(actual.contains("[PERSON_"), "{actual}");
            for original in originals {
                assert!(!actual.contains(original), "{actual}");
            }
            assert!(!memory.matches(&expected));
            assert!(!disk.matches(&actual));
            disk.check_spill().unwrap();
        }
    }
}

#[test]
fn pii_scrub_spilled_shorter_original_survives_allowlist_overlap() {
    let policy = PiiScrubPolicy {
        allowlist_terms: vec!["Smith. public".into()],
        ..anonymous()
    };
    for force_spill in [false, true] {
        let mut detector = Detector::new(&policy).unwrap();
        if force_spill {
            detector.set_limits(100, 1);
        }
        detector.begin_discovery();
        for value in ["Bob.", "Bob. Smith."] {
            detector.replace(value, Some(detect::PERSON), false, |_, _, _| {});
        }
        detector.finish_source(true);
        detector.prepare_matcher().unwrap();
        assert_eq!(detector.scratch_path().is_some(), force_spill);

        let actual = detector.replace("Bob. Smith. public", None, false, |_, _, _| {});
        assert_eq!(actual, "[PERSON_001] Smith. public");
        assert!(!detector.matches(&actual));
        assert_eq!(
            detector.replace("Bob. Smith.", None, false, |_, _, _| {}),
            "[PERSON_002]"
        );
        detector.check_spill().unwrap();
    }
}

#[test]
fn pii_scrub_spilled_shorter_address_survives_phone_overlap() {
    let line = "12 Main St. one two three four five six seven eight nine ten +31 6 1234 5678";
    for force_spill in [false, true] {
        let mut detector = Detector::new(&anonymous()).unwrap();
        if force_spill {
            detector.set_limits(100, 1);
        }
        detector.begin_discovery();
        detector.replace("12 Main St.", Some(detect::ADDRESS), false, |_, _, _| {});
        // The ID hint suppresses phone detection while the address label captures the full line.
        detector.replace(
            &format!("address: {line}"),
            Some(detect::ID),
            false,
            |_, _, _| {},
        );
        detector.finish_source(true);
        detector.prepare_matcher().unwrap();
        assert_eq!(detector.scratch_path().is_some(), force_spill);

        let mut reserved = Vec::new();
        let actual = detector.replace(line, None, false, |kind, value, _| {
            reserved.push((kind, value.to_owned()));
        });
        assert_eq!(
            reserved,
            [
                (detect::ADDRESS, "12 Main St.".to_owned()),
                (detect::PHONE, "+31 6 1234 5678".to_owned()),
            ]
        );
        assert_eq!(
            actual,
            "[ADDRESS_001] one two three four five six seven eight nine ten [PHONE_001]"
        );
        assert!(!detector.matches(&actual));
        assert_eq!(
            detector.replace(line, Some(detect::ID), false, |_, _, _| {}),
            "[ADDRESS_002]"
        );
        detector.check_spill().unwrap();
    }
}

#[test]
fn pii_scrub_spilled_overlapping_originals_stop_after_reservation() {
    let mut detector = Detector::new(&anonymous()).unwrap();
    detector.set_limits(100, 1);
    detector.begin_discovery();
    let mut spill = spill::Spill::new().unwrap();
    for count in 13..=44 {
        let value = "ann ".repeat(count).trim_end().to_owned();
        detector.replace(&value, Some(detect::PERSON), false, |_, _, _| {});
        spill
            .insert(detect::Entry::Original(value, detect::PERSON))
            .unwrap();
    }
    // Cover the four words left after 93 full matches with a short original.
    detector.replace("ann ann ann ann", Some(detect::PERSON), false, |_, _, _| {});
    detector.finish_source(true);
    detector.prepare_matcher().unwrap();
    assert!(detector.scratch_path().is_some());

    let cell = "ann ".repeat(4096);
    let actual = detector.replace(&cell, None, false, |_, _, _| {});
    assert_eq!(actual, "[PERSON_001] ".repeat(93) + "[PERSON_002] ");
    detector.check_spill().unwrap();

    spill.prepare_matcher().unwrap();
    let mut accepted = 0;
    spill
        .visit_matches(&cell, &AtomicBool::new(false), |start, stop, kind| {
            assert_eq!(kind, detect::PERSON);
            assert_eq!(stop - start, (4096 - start / 4).min(44) * 4 - 1);
            accepted += 1;
            true
        })
        .unwrap();
    assert_eq!(accepted, 4096 - 12);
    // One cached prefix with 32 lengths, then one key lookup per accepted start.
    assert_eq!(spill.long_lookups.get(), 32 + accepted);
}

#[test]
fn pii_scrub_spilled_dense_prefix_probes_only_distinct_lengths() {
    let mut spill = spill::Spill::new().unwrap();
    spill.begin_source().unwrap();
    for i in 0..50_000 {
        // Only the 11-byte candidates end just before a space in repeated "ann ".
        let dots = if i % 33 == 0 { 3 } else { 1 + 4 * (i % 33) };
        let value = format!("Ann{i:05}{}", ".".repeat(dots));
        spill
            .insert(detect::Entry::Original(value, detect::PERSON))
            .unwrap();
    }
    spill.finish_source(true).unwrap();
    spill.prepare_matcher().unwrap();

    let cancel = AtomicBool::new(false);
    let cell = "ann ".repeat(16_384);
    let started = std::time::Instant::now();
    assert!(spill.matches(&cell, &cancel).unwrap().is_empty());
    assert_eq!(spill.long_lookups.get(), 33 + 16_384 - 2);

    spill.long_lookups.set(0);
    let hit = "ann49995...";
    assert_eq!(
        spill.matches(hit, &cancel).unwrap(),
        [(0, hit.len(), detect::PERSON)]
    );
    assert_eq!(spill.long_lookups.get(), 33 + 1);
    let elapsed = started.elapsed();
    assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
}

#[test]
fn pii_scrub_spilled_sparse_lengths_bound_lookups_and_allow_cancellation() {
    let mut spill = spill::Spill::new().unwrap();
    let cell = "!".repeat(65_536);
    for value in ["Bob.".to_owned(), format!("Bob{}", "!".repeat(65_533))] {
        spill
            .insert(detect::Entry::Original(value, detect::PERSON))
            .unwrap();
    }
    spill.prepare_matcher().unwrap();
    let cancel = AtomicBool::new(false);
    let started = std::time::Instant::now();
    assert!(spill.matches(&cell, &cancel).unwrap().is_empty());
    let elapsed = started.elapsed();
    assert_eq!(spill.long_lookups.get(), 1);
    assert!(elapsed < std::time::Duration::from_secs(1), "{elapsed:?}");
    cancel.store(true, Ordering::Release);
    assert!(spill.matches(&cell, &cancel).is_err());
    assert_eq!(spill.long_lookups.get(), 1);

    let mut detector = Detector::new(&anonymous()).unwrap();
    detector.set_limits(100, 1);
    detector.begin_discovery();
    for value in ["seed", "Bob."] {
        detector.replace(value, Some(detect::PERSON), false, |_, _, _| {});
    }
    detector.finish_source(true);
    detector.prepare_matcher().unwrap();
    let (_dir, input, output) = fixture();
    fs::write(input.join("records.txt"), "abcé Bob.").unwrap();
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
    let source = &plan.scope.sources[0];
    let mut pass = Pass::new(&mut detector, &plan.policy, source, &cancel, 0);
    assert!(pass.text("abcé Bob.", "body", None, None).is_empty());
    assert_eq!(pass.check_spill().unwrap_err().to_string(), "Cancelled");
}

#[test]
fn pii_scrub_spilled_many_lengths_use_byte_prefix_and_longest_bounded_match() {
    let mut spill = spill::Spill::new().unwrap();
    for len in 1..=33 {
        let value = format!("ééa{}", ".".repeat(len));
        spill
            .insert(detect::Entry::Original(value, detect::PERSON))
            .unwrap();
    }
    spill.begin_source().unwrap();
    spill
        .insert(detect::Entry::Original(
            format!("ééa{}", ".".repeat(34)),
            detect::PERSON,
        ))
        .unwrap();
    spill.finish_source(false).unwrap();
    spill.prepare_matcher().unwrap();
    let text = "abcé ééA...x";
    let matches = spill.matches(text, &AtomicBool::new(false)).unwrap();
    let start = text.find("éé").unwrap();
    let expected = [
        (start, text.len() - 2, detect::PERSON),
        (start, text.len() - 3, detect::PERSON),
    ];
    assert_eq!(matches, expected);
    // One absent prefix, 33 lengths, two hits and one miss ending at the cell boundary.
    assert_eq!(spill.long_lookups.get(), 1 + 33 + 3);

    spill
        .insert(detect::Entry::Original("A.".into(), detect::PERSON))
        .unwrap();
    spill.prepare_matcher().unwrap();
    spill.long_lookups.set(0);
    let matches = spill.matches(text, &AtomicBool::new(false)).unwrap();
    assert_eq!(matches, expected);
    // The shorter minimum also admits "..x" (absent prefix) and ".x" (short key miss).
    assert_eq!(spill.long_lookups.get(), 1 + 33 + 3 + 1 + 1);

    spill.long_lookups.set(0);
    assert_eq!(
        spill.matches("A.", &AtomicBool::new(false)).unwrap(),
        [(0, 2, detect::PERSON)]
    );
    assert_eq!(spill.long_lookups.get(), 1);
}

#[test]
fn pii_scrub_spill_accepts_symlinked_temp_root_and_cleans_up() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let real = root.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = root.path().join("link");
    symlink(&real, &link).unwrap();
    let spill = spill::Spill::new_in(&link).unwrap();
    let dir = spill.path().to_owned();
    assert_eq!(dir.parent().unwrap(), real.canonicalize().unwrap());
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    let file = dir.join("scratch.sqlite");
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    drop(spill);
    assert!(!dir.exists());
}

#[test]
fn pii_scrub_spilled_numbers_keep_sequence_and_remove_private_scratch() {
    use std::os::unix::fs::PermissionsExt;
    let mut memory = Detector::new(&anonymous()).unwrap();
    let mut disk = Detector::new(&anonymous()).unwrap();
    disk.set_limits(2, 2);
    for (index, number) in (1..=15).chain([1, 3, 2, 15, 7, 16, 1]).enumerate() {
        assert_eq!(disk.scratch_path().is_some(), index > 2);
        let value = format!("person{number}");
        for detector in [&mut memory, &mut disk] {
            let actual = detector.replace(&value, Some(detect::PERSON), false, |_, _, _| {});
            assert_eq!(actual, format!("[PERSON_{number:03}]"));
            assert!(!detector.matches(&actual));
            detector.check_spill().unwrap();
        }
        assert!(memory.scratch_path().is_none());
        if number == 3 {
            assert!(disk.scratch_path().is_some());
        }
    }
    let dir = disk.scratch_path().unwrap().to_owned();
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    let file = dir.join("scratch.sqlite");
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    drop(disk);
    assert!(!dir.exists());
}

#[test]
fn pii_scrub_retried_interrupted_write_allows_later_skip() {
    use std::io::{self, Write};
    struct InterruptOnce(fs::File, bool);
    impl Write for InterruptOnce {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !std::mem::replace(&mut self.1, true) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
    let (_dir, input, output) = fixture();
    fs::write(input.join("a.txt"), "clean").unwrap();
    let plan = preview(&[input], &output, anonymous(), &[]).unwrap();
    let mut detector = Detector::new(&plan.policy).unwrap();
    let cancel = AtomicBool::new(false);
    let mut dir = job::Directory::open(&output).unwrap();
    let pass = Pass::new(
        &mut detector,
        &plan.policy,
        &plan.scope.sources[0],
        &cancel,
        0,
    );
    let mut record = catalog::FileRecord::default();
    let result = dir.stage_with_output(
        0,
        pass,
        &mut record,
        |file| InterruptOnce(file, false),
        |_, output| {
            output.write_all(b"retried")?;
            assert_eq!(output.size, 7);
            anyhow::bail!("malformed input")
        },
    );
    assert!(result.unwrap().is_none());
    assert!(record.reason.is_some());
    assert_eq!(fs::read_dir(output).unwrap().count(), 0);
}

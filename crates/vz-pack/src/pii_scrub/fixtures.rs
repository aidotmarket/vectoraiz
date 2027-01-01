use std::{
    io::{Cursor, Read, Write},
    path::Path,
};

pub fn xlsx(path: &Path, values: [&str; 3]) {
    let sample = include_bytes!("../../tests/fixtures/office-public/WithVariousData.xlsx");
    let mut source = zip::ZipArchive::new(Cursor::new(sample)).unwrap();
    let mut writer = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for idx in 0..source.len() {
        let mut part = source.by_index(idx).unwrap();
        let name = part.name().to_owned();
        let mut content = Vec::new();
        part.read_to_end(&mut content).unwrap();
        if matches!(
            name.as_str(),
            "xl/worksheets/sheet2.xml" | "xl/worksheets/sheet3.xml"
        ) {
            let values = if name.contains("sheet2") {
                values
            } else {
                ["Address", "8 Main Street", "9 West Road"]
            };
            let rows = values
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    format!(
                        r#"<row r="{0}"><c r="A{0}" t="inlineStr"><is><t>{v}</t></is></c></row>"#,
                        i + 1
                    )
                })
                .collect::<String>();
            content = String::from_utf8(content)
                .unwrap()
                .replace("<sheetData/>", &format!("<sheetData>{rows}</sheetData>"))
                .replace("ref=\"A1\"", "ref=\"A1:A3\"")
                .into_bytes();
        }
        writer
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&content).unwrap();
    }
    writer.finish().unwrap();
}

#[cfg(feature = "test-support")]
pub fn parquet(path: &Path, heading: &str, value: &str) {
    use arrow_array::{ArrayRef, RecordBatch, StringArray};
    let column = std::sync::Arc::new(StringArray::from(vec![value])) as ArrayRef;
    let batch = RecordBatch::try_from_iter([(heading, column)]).unwrap();
    let mut writer = parquet::arrow::ArrowWriter::try_new(
        std::fs::File::create(path).unwrap(),
        batch.schema(),
        None,
    )
    .unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
}

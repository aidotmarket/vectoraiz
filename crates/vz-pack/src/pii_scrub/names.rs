use super::*;
use unicode_normalization::UnicodeNormalization;

fn validate(segment: &str) -> Result<()> {
    ensure!(
        !matches!(segment, "" | "." | "..")
            && !segment.contains(['/', '\\'])
            && !segment.chars().any(char::is_control),
        "invalid_source_selection"
    );
    Ok(())
}

fn split(name: &str) -> (&str, &str) {
    let path = Path::new(name);
    let stem = path.file_stem().unwrap().to_str().unwrap();
    (stem, &name[stem.len()..])
}

pub(super) fn discover(detector: &mut Detector, relative: &str) -> Result<()> {
    let mut segments = relative.split('/').peekable();
    while let Some(segment) = segments.next() {
        validate(segment)?;
        let value = if segments.peek().is_some() {
            segment
        } else {
            split(segment).0
        };
        detector.path_segment(value, false);
    }
    Ok(())
}

fn key(path: &str) -> String {
    path.to_lowercase().nfc().collect()
}

pub(super) fn resolve(
    detector: &mut Detector,
    sources: &mut [Source],
    cancel: &AtomicBool,
) -> Result<()> {
    // Reserve directories first so an extensionless file cannot shadow one.
    let mut folders = BTreeMap::new();
    let mut names = Vec::with_capacity(sources.len());
    for source in sources.iter() {
        check(cancel)?;
        let mut segments = source.label.split('/');
        let name = segments.next_back().unwrap();
        let mut parent = String::new();
        for segment in segments {
            let clean = detector.path_segment(segment, false);
            validate(&clean)?;
            parent.push_str(&clean);
            // Reuse the same spelling when selected trees differ only by case.
            let spelling = folders
                .entry(key(&parent))
                .or_insert_with(|| parent.clone());
            parent.clone_from(spelling);
            parent.push('/');
        }
        let (stem, extension) = split(name);
        let clean = detector.path_segment(stem, false);
        validate(&clean)?;
        names.push((parent + &clean, extension.to_owned()));
    }
    let mut occupied: BTreeSet<_> = folders.into_keys().collect();
    let mut counters = BTreeMap::new();
    for (source, (stem, extension)) in sources.iter_mut().zip(names) {
        check(cancel)?;
        let (base, suffix) =
            match stem.split_at_checked(stem.len().saturating_sub("-cleaned".len())) {
                Some((base, suffix)) if suffix.eq_ignore_ascii_case("-cleaned") => (base, suffix),
                _ => (stem.as_str(), "-cleaned"),
            };
        let number = counters
            .entry(key(&format!("{base}{suffix}{extension}")))
            .or_insert(0);
        loop {
            *number += 1;
            let target = if *number == 1 {
                format!("{base}{suffix}{extension}")
            } else {
                format!("{base}-{number}{suffix}{extension}")
            };
            if occupied.insert(key(&target)) {
                // Only the export label changes. Column policy keys use source.path.
                source.label = target;
                break;
            }
        }
    }
    Ok(())
}

pub(super) fn leaks(detector: &mut Detector, relative: &str) -> bool {
    relative.split('/').any(|segment| {
        validate(segment).is_err()
            || detector.path_segment(segment, true) != segment.nfc().collect::<String>()
    })
}

use super::*;
use anyhow::Context;
use std::{
    fs::{self, Metadata},
    io::Read,
};
use vz_core::estate_inventory::{
    canonicalize_user_root, open_inventory_source, validate_root_path,
};

pub(super) fn path_string(path: &Path) -> Result<String> {
    Ok(path.to_str().context("Select Unicode paths")?.to_owned())
}

fn output_path(path: &Path) -> Result<PathBuf> {
    validate_root_path(path)?;
    if path.try_exists()? {
        let path = canonicalize_user_root(path)?;
        ensure!(path.is_dir(), "invalid_output");
        return Ok(path);
    }
    ensure!(!path.is_symlink(), "symlink_skipped");
    Ok(
        canonicalize_user_root(path.parent().context("Missing output parent")?)?
            .join(path.file_name().context("Missing output folder name")?),
    )
}

#[cfg(unix)]
fn contains_identity(parent: &Path, child: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let metadata = parent.metadata()?;
    for ancestor in child.ancestors() {
        let other = ancestor.metadata()?;
        if metadata.dev() == other.dev() && metadata.ino() == other.ino() {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(unix))]
fn contains_identity(parent: &Path, child: &Path) -> Result<bool> {
    Ok(child.starts_with(parent))
}

fn excluded(path: &Path, private: &[PathBuf]) -> Result<bool> {
    for dir in private {
        if path.starts_with(dir) || dir.try_exists()? && contains_identity(dir, path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn find_io_error(error: &anyhow::Error) -> Option<&std::io::Error> {
    // ParquetError::External exposes its wrapped error through Error::source.
    error.chain().find_map(|cause| cause.downcast_ref())
}

pub fn access_error(error: &anyhow::Error) -> String {
    use std::io::ErrorKind;
    if let Some(errno) = error.downcast_ref::<rustix::io::Errno>() {
        return access_error(&std::io::Error::from(*errno).into());
    }
    let io = find_io_error(error);
    if io.is_some_and(|io| io.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())) {
        return "symlink_skipped".into();
    }
    let message = error.to_string();
    for code in [
        "insufficient_disk_space",
        "invalid_source_selection",
        "invalid_output",
        "invalid_policy",
        "private_storage",
        "output_overlap",
        "output_not_empty",
        "symlink_skipped",
    ] {
        if message == code
            || (code == "private_storage"
                && message == "Choose a scope outside private review storage")
        {
            return code.into();
        }
    }
    if message == "Cancelled" {
        return "cancelled".into();
    }
    if io.is_some_and(|io| io.raw_os_error() == Some(rustix::io::Errno::NOSPC.raw_os_error())) {
        return "insufficient_disk_space".into();
    }
    match io.map(|io| io.kind()) {
        Some(ErrorKind::PermissionDenied) => "permission_denied. Check macOS System Settings > Privacy & Security > Files and Folders".into(),
        Some(ErrorKind::NotFound) => "not_found".into(),
        Some(ErrorKind::NotADirectory) => "symlink_skipped".into(),
        _ => "access_unavailable".into(),
    }
}

pub(super) fn open_preview_source(
    path: &Path,
    roots: &[PathBuf],
    private: &[PathBuf],
) -> Result<fs::File> {
    validate_root_path(path)?;
    ensure!(
        roots.iter().any(|root| path.starts_with(root)),
        "Outside selected roots"
    );
    ensure!(
        !private.iter().any(|dir| path.starts_with(dir)),
        "private_storage"
    );
    for dir in private {
        if dir.try_exists()? {
            open_inventory_source(path, false, Some(dir))?;
        }
    }
    open_inventory_source(path, false, None)
}

pub fn resolve_source(path: &Path, private: &[PathBuf]) -> Result<PathBuf> {
    let path = canonicalize_user_root(path)?;
    ensure!(!excluded(&path, private)?, "private_storage");
    open_inventory_source(&path, path.is_dir(), None)?;
    Ok(path)
}

#[derive(Default, Serialize)]
pub struct SourceList {
    total_files: u64,
    total_bytes: u64,
    truncated: bool,
    files: Vec<ListedFile>,
}

#[derive(Serialize)]
struct ListedFile {
    path: PathBuf,
    relative_path: PathBuf,
    name: String,
    kind: String,
    size_bytes: u64,
}

/// Metadata only. Check every component of each discovered path without
/// re-canonicalizing descendants or opening their contents for a preview.
pub fn list_sources(paths: &[PathBuf], private: &[PathBuf]) -> Result<SourceList> {
    let mut roots = paths
        .iter()
        .map(|path| resolve_source(path, private))
        .collect::<Result<Vec<_>>>()?;
    roots.sort();
    roots.dedup();
    let mut list = SourceList::default();
    let mut previous: Option<&Path> = None;
    for root in &roots {
        if previous.is_some_and(|parent| root.starts_with(parent)) {
            continue;
        }
        previous = Some(root);
        let mut walk = walkdir::WalkDir::new(root)
            .follow_links(false)
            .follow_root_links(false)
            .sort_by_file_name()
            .into_iter();
        while let Some(entry) = walk.next() {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type().is_dir() {
                if excluded(path, private)? {
                    walk.skip_current_dir();
                } else {
                    open_inventory_source(path, true, None)?;
                }
                continue;
            }
            if !entry.file_type().is_file() || path.to_str().is_none() {
                continue;
            }
            let metadata = open_inventory_source(path, false, None)?.metadata()?;
            if !metadata.is_file() {
                continue;
            }
            list.total_files += 1;
            list.total_bytes = list
                .total_bytes
                .checked_add(metadata.len())
                .context("File size overflow")?;
            if list.files.len() == 500 {
                list.truncated = true;
                continue;
            }
            let name = path_string(Path::new(entry.file_name()))?;
            list.files.push(ListedFile {
                path: path.to_owned(),
                relative_path: if root == path {
                    PathBuf::from(&name)
                } else {
                    path.strip_prefix(root)?.to_owned()
                },
                name,
                kind: path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .unwrap_or("file")
                    .to_ascii_lowercase(),
                size_bytes: metadata.len(),
            });
        }
    }
    Ok(list)
}

pub(super) struct HashReader<'a> {
    pub file: fs::File,
    pub cancel: &'a AtomicBool,
    pub hash: sha2::Sha256,
}

impl Read for HashReader<'_> {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        use sha2::Digest;
        if self.cancel.load(Ordering::Acquire) {
            return Err(std::io::Error::other("Cancelled"));
        }
        let count = self.file.read(data)?;
        self.hash.update(&data[..count]);
        Ok(count)
    }
}

pub(super) struct Source {
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
    relative: String,
    pub kind: String,
    pub label: String,
    pub hash: String,
}

impl Source {
    pub fn open(&self) -> Result<fs::File> {
        open_inventory_source(&self.path, false, None)
    }

    pub fn verify(&self, hash: &str) -> Result<()> {
        ensure!(hash == self.hash, "Source changed");
        Ok(())
    }

    pub fn read(&self, cancel: &AtomicBool) -> Result<Vec<u8>> {
        use sha2::Digest;
        let mut reader = HashReader {
            file: self.open()?,
            cancel,
            hash: sha2::Sha256::new(),
        };
        let mut data = Vec::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            data.extend_from_slice(&buffer[..count]);
        }
        self.verify(&format!("{:x}", reader.hash.finalize()))?;
        Ok(data)
    }
}

fn rejected(path: &Path, reason: &'static str) -> catalog::FileRecord {
    let meta = fs::symlink_metadata(path).ok();
    catalog::FileRecord {
        path: path.to_owned(),
        reason: Some(reason),
        size: meta.as_ref().map(Metadata::len),
        mtime: meta.as_ref().map(catalog::mtime),
        ..Default::default()
    }
}

pub(super) fn access_code(reason: &str) -> &'static str {
    match reason {
        "symlink_skipped" => "symlink_refused",
        "private_storage" => "private_storage",
        "not_found" => "not_found",
        "insufficient_disk_space" => "insufficient_disk_space",
        "output_not_empty" => "output_not_empty",
        "output_overlap" => "output_overlap",
        _ if reason.starts_with("permission_denied.") => "permission_denied",
        _ => "access_unavailable",
    }
}

pub(super) struct Scope {
    pub roots: Vec<PathBuf>,
    pub output: PathBuf,
    private: Vec<PathBuf>,
    pub sources: Vec<Source>,
    pub excluded_files: BTreeSet<PathBuf>,
    pub skipped: u64,
    pub rejected: Vec<catalog::FileRecord>,
    pub warnings: Vec<String>,
}

impl Scope {
    pub fn new(roots: &[PathBuf], output: &Path, private: &[PathBuf]) -> Result<Self> {
        ensure!(!roots.is_empty(), "invalid_source_selection");
        let roots = roots
            .iter()
            .map(|root| resolve_source(root, private))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            roots,
            output: output_path(output)?,
            private: private.to_vec(),
            sources: vec![],
            excluded_files: BTreeSet::new(),
            skipped: 0,
            rejected: vec![],
            warnings: vec![],
        })
    }

    pub fn validate_output(&self) -> Result<()> {
        let output = &self.output;
        let exists = output.try_exists()?;
        let parent = if exists {
            output.as_path()
        } else {
            output.parent().context("Missing output parent")?
        };
        open_inventory_source(parent, true, None)?;
        ensure!(exists || !output.is_symlink(), "symlink_skipped");
        for root in self.roots.iter().chain(&self.private) {
            let category = if self.private.contains(root) {
                "private_storage"
            } else {
                "output_overlap"
            };
            ensure!(
                !root.starts_with(output) && !output.starts_with(root),
                category
            );
            if root.try_exists()? {
                ensure!(
                    !(contains_identity(root, parent)?
                        || exists && contains_identity(output, root)?),
                    category
                );
            }
        }
        if exists {
            for entry in fs::read_dir(output)? {
                ensure!(entry?.file_name() == ".DS_Store", "output_not_empty");
            }
        }
        Ok(())
    }

    pub fn discover(&mut self, policy: &PiiScrubPolicy, cancel: &AtomicBool) -> Result<()> {
        self.sources.clear();
        self.skipped = 0;
        self.rejected.clear();
        self.warnings.clear();
        self.validate_output()?;
        let mut seen = BTreeSet::new();
        for (index, root) in self.roots.iter().enumerate() {
            ensure!(!excluded(root, &self.private)?, "private_storage");
            open_inventory_source(root, root.is_dir(), None)?;
            let mut walk = walkdir::WalkDir::new(root)
                .follow_links(false)
                .follow_root_links(false)
                .sort_by_file_name()
                .into_iter();
            while let Some(entry) = walk.next() {
                check(cancel)?;
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        self.skipped += 1;
                        if let Some(path) = error.path() {
                            self.rejected.push(rejected(path, "access_unavailable"));
                        }
                        self.warnings
                            .push(access_error(&std::io::Error::from(error).into()));
                        continue;
                    }
                };
                let path = entry.path();
                if entry.file_type().is_dir() {
                    let rejection = if excluded(path, &self.private)? {
                        Some("private_storage".into())
                    } else {
                        open_inventory_source(path, true, None)
                            .err()
                            .map(|e| access_error(&e))
                    };
                    if let Some(reason) = rejection {
                        self.rejected.push(rejected(path, access_code(&reason)));
                        self.warnings.push(reason);
                        walk.skip_current_dir();
                        self.skipped += 1;
                    }
                    continue;
                }
                if !entry.file_type().is_file() || path.to_str().is_none() {
                    if entry.file_type().is_symlink() {
                        self.warnings.push("symlink_skipped".into());
                    }
                    self.rejected.push(rejected(
                        path,
                        if entry.file_type().is_symlink() {
                            "symlink_refused"
                        } else {
                            "unsupported_entry"
                        },
                    ));
                    self.skipped += 1;
                    continue;
                }
                if !seen.insert(path.to_owned()) {
                    continue;
                }
                if self.excluded_files.contains(path) {
                    self.rejected.push(rejected(path, "excluded_by_user"));
                    continue;
                }
                let extension = path.extension().and_then(|x| x.to_str());
                let kind = extension.unwrap_or("txt").to_ascii_lowercase();
                if !formats::supported(&kind) {
                    self.rejected.push(rejected(path, "unsupported_format"));
                    self.skipped += 1;
                    self.warnings
                        .push("Skipped unsupported file format.".into());
                    continue;
                }
                let file = match open_inventory_source(path, false, None) {
                    Ok(file) => file,
                    Err(error) => {
                        self.rejected
                            .push(rejected(path, access_code(&access_error(&error))));
                        self.warnings.push(access_error(&error));
                        self.skipped += 1;
                        continue;
                    }
                };
                let meta = file.metadata()?;
                let (size, hash) = crate::hash_reader(file, &|| check(cancel))?;
                let name = path_string(Path::new(entry.file_name()))?;
                let relative = if path == root {
                    name.clone()
                } else {
                    path_string(path.strip_prefix(root)?)?
                };
                let label = if policy.neutralize_filenames {
                    let id = format!("dataset-{:06}", self.sources.len() + 1);
                    if extension.is_some() {
                        format!("{id}.{kind}")
                    } else {
                        id
                    }
                } else {
                    relative.clone()
                };
                let relative = if self.roots.len() == 1 {
                    relative
                } else {
                    format!("{index}/{relative}")
                };
                self.sources.push(Source {
                    size,
                    mtime: catalog::mtime(&meta),
                    path: path.to_owned(),
                    relative,
                    kind,
                    label,
                    hash,
                });
            }
        }
        self.warnings.sort();
        self.warnings.dedup();
        if self.skipped > 0 {
            self.warnings
                .push("Skipped links, private, special or unavailable entries.".into());
        }
        Ok(())
    }

    pub fn manifest(&self) -> Result<String> {
        let pairs: BTreeMap<_, _> = self
            .sources
            .iter()
            .map(|s| (&s.relative, &s.hash))
            .collect();
        canonical_hash(&pairs)
    }
}

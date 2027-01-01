use super::*;
use anyhow::Context;
use std::{fs, io::Read};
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
        ensure!(path.is_dir(), "Output must be a folder");
        return Ok(path);
    }
    ensure!(!path.is_symlink(), "Output link is unavailable");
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

pub fn resolve_source(path: &Path, private: &[PathBuf]) -> Result<PathBuf> {
    let path = canonicalize_user_root(path)?;
    ensure!(!excluded(&path, private)?, "Private storage is excluded");
    open_inventory_source(&path, path.is_dir(), None)?;
    Ok(path)
}

pub(super) struct Source {
    path: PathBuf,
    relative: String,
    pub kind: String,
    pub label: String,
    hash: String,
}

impl Source {
    pub fn read(&self) -> Result<Vec<u8>> {
        let file = open_inventory_source(&self.path, false, None)?;
        let mut data = Vec::new();
        file.take(512 * 1024 * 1024 + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() <= 512 * 1024 * 1024 && sha256(&data) == self.hash,
            "Source changed or exceeds limit"
        );
        Ok(data)
    }
}

pub(super) struct Scope {
    pub roots: Vec<PathBuf>,
    pub output: PathBuf,
    private: Vec<PathBuf>,
    pub sources: Vec<Source>,
    pub skipped: u64,
    pub warnings: Vec<String>,
}

impl Scope {
    pub fn new(roots: &[PathBuf], output: &Path, private: &[PathBuf]) -> Result<Self> {
        ensure!(!roots.is_empty(), "Select at least one source");
        let roots = roots
            .iter()
            .map(|root| resolve_source(root, private))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            roots,
            output: output_path(output)?,
            private: private.to_vec(),
            sources: vec![],
            skipped: 0,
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
        ensure!(exists || !output.is_symlink(), "Output path changed");
        for root in self.roots.iter().chain(&self.private) {
            ensure!(
                !root.starts_with(output) && !output.starts_with(root),
                "Choose a separate output folder"
            );
            if root.try_exists()? {
                ensure!(
                    !contains_identity(root, parent)?
                        && !(exists && contains_identity(output, root)?),
                    "Output overlaps a source or private storage"
                );
            }
        }
        if exists {
            ensure!(
                fs::read_dir(output)?.next().is_none(),
                "Choose an empty output folder"
            );
        }
        Ok(())
    }

    pub fn discover(&mut self, policy: &PiiScrubPolicy, cancel: &AtomicBool) -> Result<()> {
        self.sources.clear();
        self.skipped = 0;
        self.warnings.clear();
        self.validate_output()?;
        let mut seen = BTreeSet::new();
        for (index, root) in self.roots.iter().enumerate() {
            ensure!(
                !excluded(root, &self.private)?,
                "Private storage is excluded"
            );
            open_inventory_source(root, root.is_dir(), None)?;
            let mut walk = walkdir::WalkDir::new(root)
                .follow_links(false)
                .follow_root_links(false)
                .sort_by_file_name()
                .into_iter();
            while let Some(entry) = walk.next() {
                check(cancel)?;
                let Ok(entry) = entry else {
                    self.skipped += 1;
                    continue;
                };
                let path = entry.path();
                if entry.file_type().is_dir() {
                    if open_inventory_source(path, true, None).is_err()
                        || excluded(path, &self.private)?
                    {
                        walk.skip_current_dir();
                        self.skipped += 1;
                    }
                    continue;
                }
                if !entry.file_type().is_file() || path.to_str().is_none() {
                    self.skipped += 1;
                    continue;
                }
                if !seen.insert(path.to_owned()) {
                    continue;
                }
                let kind = path
                    .extension()
                    .and_then(|x| x.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let file = match open_inventory_source(path, false, None) {
                    Ok(file) => file,
                    Err(_) => {
                        self.skipped += 1;
                        continue;
                    }
                };
                let (_, hash) = crate::hash_reader(file, &|| check(cancel))?;
                let name = path_string(Path::new(entry.file_name()))?;
                let relative = if path == root {
                    name.clone()
                } else {
                    path_string(path.strip_prefix(root)?)?
                };
                let label = if policy.neutralize_filenames {
                    format!("dataset-{:06}.{kind}", self.sources.len() + 1)
                } else {
                    name
                };
                let relative = if self.roots.len() == 1 {
                    relative
                } else {
                    format!("{index}/{relative}")
                };
                self.sources.push(Source {
                    path: path.to_owned(),
                    relative,
                    kind,
                    label,
                    hash,
                });
            }
        }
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

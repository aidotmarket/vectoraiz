//! Gateway export: verify outside the source, then publish with one directory rename.
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    hash::{BuildHasher, Hasher},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The server may have published the pack, but its rename acknowledgement was lost.
/// CLI callers must distinguish this from ordinary failure using exit code 3.
#[derive(Debug)]
pub struct PublicationOutcomeUnknown {
    destination: String,
    source: String,
    staging: String,
    id: String,
    cause: russh_sftp::client::error::Error,
}

impl std::fmt::Display for PublicationOutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SFTP publication outcome unknown: publication may or may not have happened at {}; list {}/vz/{}; if it exists with all files, the export completed; if not, the pack is still in {}/{}.partial-* and a retry with the same pack id is safe", self.destination, self.source, self.id, self.staging, self.id)
    }
}

impl std::error::Error for PublicationOutcomeUnknown {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Export CLI exit codes: 1 for ordinary failure, 3 for uncertain publication.
pub fn exit_code(error: &anyhow::Error) -> i32 {
    if error.is::<PublicationOutcomeUnknown>()
        || error.is::<crate::review_transfer::PromotionOutcomeUnknown>()
    {
        3
    } else {
        1
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PackFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

fn hash_file(path: &Path) -> Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut buffer = vec![0; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        size += n as u64;
    }
    Ok((size, format!("{:x}", hash.finalize())))
}

fn regular(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    !metadata.file_type().is_symlink()
}

/// Include the manifest itself; refuse links, special files and unmanifested payloads.
pub(crate) fn inventory(pack: &Path, id: &str) -> Result<Vec<PackFile>> {
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "pack-id must contain only ASCII letters, digits, '-' or '_' (1–128 characters)"
    );
    ensure!(
        regular(&fs::symlink_metadata(pack)?),
        "pack must not be a link"
    );
    let manifest = crate::verify(pack).context("pack verification failed; export refused")?;
    let expected = manifest["files"].as_object().context("manifest files")?;
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(pack).min_depth(1) {
        let entry = entry?;
        ensure!(
            regular(&fs::symlink_metadata(entry.path())?),
            "pack links/reparse points are not supported"
        );
        if entry.file_type().is_dir() {
            continue;
        }
        ensure!(
            entry.file_type().is_file(),
            "pack contains a non-regular file"
        );
        let mut parts = Vec::new();
        for component in entry.path().strip_prefix(pack)?.components() {
            let std::path::Component::Normal(part) = component else {
                anyhow::bail!("unsafe pack path");
            };
            let part = part.to_str().context("pack paths must be UTF-8")?;
            ensure!(!part.contains(['\\', ':']), "unsafe pack path");
            parts.push(part);
        }
        let name = parts.join("/");
        let (size, hash) = hash_file(entry.path())?;
        if name != "manifest.json" {
            ensure!(
                expected.get(&name).and_then(Value::as_str) == Some(hash.as_str()),
                "unmanifested or changed pack file: {name}"
            );
        }
        files.insert(
            name.clone(),
            PackFile {
                path: name,
                size,
                sha256: hash,
            },
        );
    }
    ensure!(
        files.len() == expected.len() + 1,
        "pack inventory does not match manifest"
    );
    Ok(files.into_values().collect())
}

fn partial_name(id: &str) -> String {
    // RandomState seeds each hasher from OS randomness, without another dependency.
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    format!("{id}.partial-{random:016x}")
}

fn report(id: &str, mode: &str, files: &[PackFile], destination: String, start: Instant) -> Value {
    json!({"pack_id": id, "mode": mode, "files": files.iter().map(|f| json!({"path":f.path,"size":f.size,"sha256":f.sha256})).collect::<Vec<_>>(), "destination":destination, "elapsed_ms": start.elapsed().as_millis()})
}

#[cfg(unix)]
fn same_filesystem(a: &Path, b: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata(a)?.dev() == fs::metadata(b)?.dev())
}

#[cfg(windows)]
fn same_filesystem(a: &Path, b: &Path) -> Result<bool> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
    };
    fn volume(path: &Path) -> Result<u32> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // The directory handle is live and the output buffer has the required size.
        ensure!(
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } != 0,
            "cannot read volume serial: {}",
            std::io::Error::last_os_error()
        );
        Ok(unsafe { info.assume_init() }.dwVolumeSerialNumber)
    }
    Ok(volume(a)? == volume(b)?)
}

/// Export to existing source/staging directories. Interrupted partials are left alone.
pub fn folder(
    pack: &Path,
    id: &str,
    source: &Path,
    staging: &Path,
    current: Option<&crate::listing_commands::ListingReference>,
) -> Result<Value> {
    crate::listing_commands::with_reviewed(current, |guard, current, payload, terms| {
        ensure!(id == current.pack_id.to_string(), "review pack id mismatch");
        crate::review_transfer::check_input(guard, current, pack, payload)?;
        crate::sanitize::check_identifier(id, terms)?;
        let intent = std::sync::Mutex::new(None);
        let result = folder_inner(
            payload,
            id,
            source,
            staging,
            same_filesystem,
            |_| Ok(()),
            || {
                *intent.lock().unwrap() = Some(guard.intent(
                    current,
                    &format!("folder:{}:{id}", source.canonicalize()?.display()),
                )?);
                Ok(())
            },
            || {
                guard.check_accepted(current)?;
                Ok(())
            },
            || guard.check_policy(),
        )?;
        guard
            .completed(
                &intent
                    .into_inner()
                    .unwrap()
                    .context("missing folder intent")?,
                &result,
            )
            .map_err(|error| {
                crate::review_transfer::uncertain(
                    result["destination"]
                        .as_str()
                        .unwrap_or("folder destination"),
                    error,
                )
            })?;
        Ok(result)
    })
}

// Private legacy copier. No production caller can reach it without the gate.
#[cfg(test)]
fn folder_unreviewed(pack: &Path, id: &str, source: &Path, staging: &Path) -> Result<Value> {
    folder_inner(
        pack,
        id,
        source,
        staging,
        same_filesystem,
        |_| Ok(()),
        || Ok(()),
        || Ok(()),
        || Ok(()),
    )
}

/// Fault injection seam for export acceptance tests. Normal callers use `folder`.
#[cfg(test)]
fn folder_with_checks(
    pack: &Path,
    id: &str,
    source: &Path,
    staging: &Path,
    same_device: bool,
    before_rename: impl FnOnce() -> Result<()>,
) -> Result<Value> {
    folder_inner(
        pack,
        id,
        source,
        staging,
        |_, _| Ok(same_device),
        |_| Ok(()),
        before_rename,
        || Ok(()),
        || Ok(()),
    )
}

/// Fault injection after copy and before staged verification. Normal callers use `folder`.
#[cfg(test)]
fn folder_with_staged_check(
    pack: &Path,
    id: &str,
    source: &Path,
    staging: &Path,
    after_copy: impl FnOnce(&Path) -> Result<()>,
) -> Result<Value> {
    folder_inner(
        pack,
        id,
        source,
        staging,
        same_filesystem,
        after_copy,
        || Ok(()),
        || Ok(()),
        || Ok(()),
    )
}

fn check_folder_staging(
    source: &Path,
    staging: &Path,
    device_check: impl FnOnce(&Path, &Path) -> Result<bool>,
) -> Result<()> {
    ensure!(
        !staging.starts_with(source),
        "staging must be outside every gateway source"
    );
    ensure!(
        device_check(source, staging)?,
        "staging and source are on different filesystems; one atomic rename is required"
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn folder_inner(
    pack: &Path,
    id: &str,
    source: &Path,
    staging: &Path,
    device_check: impl FnOnce(&Path, &Path) -> Result<bool>,
    after_copy: impl FnOnce(&Path) -> Result<()>,
    before_rename: impl FnOnce() -> Result<()>,
    check: impl Fn() -> Result<()>,
    check_chunk: impl Fn() -> Result<()>,
) -> Result<Value> {
    let start = Instant::now();
    let files = inventory(pack, id)?;
    let source = fs::canonicalize(source).context("source must be an existing directory")?;
    let staging = fs::canonicalize(staging).context("staging must be an existing directory")?;
    ensure!(
        source.is_dir() && staging.is_dir(),
        "source and staging must be directories"
    );
    check_folder_staging(&source, &staging, device_check)?;
    let parent = source.join("vz");
    match fs::create_dir(&parent) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    ensure!(
        regular(&fs::symlink_metadata(&parent)?) && parent.is_dir(),
        "source/vz must be a directory, not a link"
    );
    ensure!(
        same_filesystem(&parent, &staging)?,
        "source/vz and staging are on different filesystems"
    );
    let destination = parent.join(id);
    ensure!(
        fs::symlink_metadata(&destination).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "export destination already exists or cannot be inspected"
    );
    let stage = staging.join(partial_name(id));
    fs::create_dir(&stage)?;
    let mut promoted = false;
    let result = (|| {
        for file in &files {
            check()?;
            let target = stage.join(&file.path);
            fs::create_dir_all(target.parent().context("file parent")?)?;
            let mut input = File::open(pack.join(&file.path))?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)?;
            let mut buffer = vec![0; 65536];
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                check_chunk()?;
                output.write_all(&buffer[..count])?;
            }
            output.sync_all()?;
        }
        after_copy(&stage)?;
        for file in &files {
            let target = stage.join(&file.path);
            ensure!(
                hash_file(&target)? == (file.size, file.sha256.clone()),
                "staged file verification failed: {}",
                file.path
            );
        }
        // Flush directory entries as well on Unix, including nested example directories.
        #[cfg(unix)]
        for entry in walkdir::WalkDir::new(&stage).contents_first(true) {
            let entry = entry?;
            if entry.file_type().is_dir() {
                File::open(entry.path())?.sync_all()?;
            }
        }
        before_rename()?;
        ensure!(
            serde_json::to_value(inventory(&stage, id)?)? == serde_json::to_value(&files)?,
            "staged inventory changed before promotion"
        );
        check()?;
        ensure!(!destination.exists(), "export destination already exists");
        publish_folder(&stage, &destination).map_err(|error| {
            let message = folder_rename_error(&error);
            anyhow::Error::new(error).context(message)
        })?;
        promoted = true;
        #[cfg(unix)]
        {
            File::open(&parent)?.sync_all()?;
            File::open(&staging)?.sync_all()?;
        }
        ensure!(
            serde_json::to_value(inventory(&destination, id)?)? == serde_json::to_value(&files)?,
            "destination inventory mismatch after promotion"
        );
        check()?;
        Ok(report(
            id,
            "folder",
            &files,
            destination.to_string_lossy().into_owned(),
            start,
        ))
    })();
    if result.is_err() && stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }
    result.map_err(|error| {
        if promoted {
            crate::review_transfer::uncertain(&destination.to_string_lossy(), error)
        } else {
            error
        }
    })
}

fn folder_rename_error(error: &std::io::Error) -> &'static str {
    #[cfg(target_os = "macos")]
    let unsupported = matches!(error.raw_os_error(), Some(45 | 22)); // ENOTSUP, EINVAL
    #[cfg(target_os = "linux")]
    let unsupported = matches!(error.raw_os_error(), Some(95 | 22 | 38)); // ENOTSUP, EINVAL, ENOSYS
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let unsupported = false;
    if unsupported {
        "filesystem does not support an exclusive (no-replace) rename; nothing was copied into the source; the pack is in staging"
    } else if error.kind() == std::io::ErrorKind::CrossesDevices {
        "atomic export rename failed (cross-device/EXDEV/ERROR_NOT_SAME_DEVICE); nothing was copied into the source; choose staging on the source filesystem"
    } else {
        "atomic export rename failed; nothing was copied into the source; the pack is in staging"
    }
}

// Refuse a destination created by another exporter between inspection and rename.
// Both native calls perform a single, non-replacing directory rename.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn publish_folder(stage: &Path, destination: &Path) -> std::io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(stage.as_os_str().as_bytes())?;
    let to = CString::new(destination.as_os_str().as_bytes())?;
    #[cfg(target_os = "macos")]
    let result = {
        unsafe extern "C" {
            fn renamex_np(
                from: *const std::ffi::c_char,
                to: *const std::ffi::c_char,
                flags: u32,
            ) -> i32;
        }
        // RENAME_EXCL: fail if the destination exists.
        unsafe { renamex_np(from.as_ptr(), to.as_ptr(), 4) }
    };
    #[cfg(target_os = "linux")]
    let result = {
        unsafe extern "C" {
            fn renameat2(
                from_fd: i32,
                from: *const std::ffi::c_char,
                to_fd: i32,
                to: *const std::ffi::c_char,
                flags: u32,
            ) -> i32;
        }
        // AT_FDCWD, RENAME_NOREPLACE.
        unsafe { renameat2(-100, from.as_ptr(), -100, to.as_ptr(), 1) }
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn publish_folder(stage: &Path, destination: &Path) -> std::io::Result<()> {
    // Windows refuses replacing an existing directory with MoveFileExW.
    fs::rename(stage, destination)
}

/// Absolute POSIX path with lexical dot/dot-dot normalization.
pub fn normalize_remote(path: &str) -> Result<String> {
    ensure!(
        path.starts_with('/') && !path.contains('\0') && !path.contains('\\'),
        "SFTP paths must be absolute POSIX paths"
    );
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

fn outside(source: &str, staging: &str) -> Result<()> {
    ensure!(
        source != "/" && staging != source && !staging.starts_with(&format!("{source}/")),
        "staging must be outside every gateway source"
    );
    Ok(())
}

pub struct SftpOptions {
    pub target: String,
    pub staging: String,
    pub identity: Option<PathBuf>,
    pub known_hosts: Option<PathBuf>,
}

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .context("home directory unavailable")?,
    ))
}

pub fn default_known_hosts() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    let base = home()?.join("Library/Application Support/com.vectoraiz.native");
    #[cfg(windows)]
    let base = PathBuf::from(std::env::var_os("APPDATA").context("APPDATA unavailable")?)
        .join("com.vectoraiz.native");
    #[cfg(not(any(target_os = "macos", windows)))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or(home()?.join(".local/share"))
        .join("com.vectoraiz.native");
    Ok(base.join("gateway-known-hosts.json"))
}

struct PinnedHost {
    host: String,
    file: PathBuf,
}

impl russh::client::Handler for PinnedHost {
    type Error = anyhow::Error;
    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool> {
        let fingerprint = key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        // Serialize first-use updates with an exclusive lock; never overwrite another pin.
        if let Some(parent) = self.file.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let lock_path = self.file.with_extension("lock");
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .context("cannot open host pin lock")?;
        // OS locks are released on process death, so an interrupted first use
        // cannot leave a stale lock that prevents a later export.
        lock.lock().context("cannot lock host pin file")?;
        let result = (|| {
            let mut pins: BTreeMap<String, String> = match fs::read(&self.file) {
                Ok(bytes) => serde_json::from_slice(&bytes).context("invalid host pin file")?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
                Err(e) => return Err(e.into()),
            };
            if let Some(pin) = pins.get(&self.host) {
                ensure!(
                    pin == &fingerprint,
                    "SFTP host key mismatch for {}; refusing connection",
                    self.host
                );
            } else {
                pins.insert(self.host.clone(), fingerprint.clone());
                let temporary = self.file.with_extension(partial_name("pins"));
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temporary)?;
                output.write_all(&serde_json::to_vec_pretty(&pins)?)?;
                output.sync_all()?;
                drop(output);
                fs::rename(&temporary, &self.file)?;
                eprintln!("Pinned SFTP host key for {}: {fingerprint}", self.host);
            }
            Ok(true)
        })();
        drop(lock);
        result
    }
}

/// Key-only SFTP export. No shell commands or password/agent authentication.
pub async fn sftp(
    pack: &Path,
    id: &str,
    options: &SftpOptions,
    current: Option<&crate::listing_commands::ListingReference>,
) -> Result<Value> {
    let policy = crate::listing_policy::system();
    policy.require_preview()?;
    let reference = current.ok_or(crate::listing_policy::ListingError::ReviewRequired)?;
    let store = crate::review_store::ReviewStore::open(&reference.store)?;
    let guard = store.lock_native_current(policy, &reference.current, &reference.library)?;
    let (payload, terms) = guard.reviewed_payload(&reference.current)?;
    ensure!(
        id == reference.current.pack_id.to_string(),
        "review pack id mismatch"
    );
    crate::review_transfer::check_input(&guard, &reference.current, pack, &payload)?;
    crate::sanitize::check_identifier(&options.target, &terms)?;
    let intent = std::sync::Mutex::new(None);
    let result = sftp_inner(
        &payload,
        id,
        options,
        || {
            guard.check_accepted(&reference.current)?;
            Ok(())
        },
        || guard.check_policy(),
        |destination, stage| {
            crate::sanitize::check_identifier(destination, &terms)?;
            *intent.lock().unwrap() =
                Some(guard.intent(&reference.current, &format!("{destination}|stage:{stage}"))?);
            Ok(())
        },
    )
    .await?;
    guard
        .completed(
            &intent
                .into_inner()
                .unwrap()
                .context("missing SFTP intent")?,
            &result,
        )
        .map_err(|error| {
            crate::review_transfer::uncertain(
                result["destination"].as_str().unwrap_or("SFTP destination"),
                error,
            )
        })?;
    Ok(result)
}

#[cfg(test)]
async fn sftp_unreviewed(pack: &Path, id: &str, options: &SftpOptions) -> Result<Value> {
    sftp_inner(pack, id, options, || Ok(()), || Ok(()), |_, _| Ok(())).await
}

async fn verify_remote(
    sftp: &russh_sftp::client::SftpSession,
    root: &str,
    files: &[PackFile],
    check: &impl Fn() -> Result<()>,
) -> Result<()> {
    let mut directories: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();
    for file in files {
        let mut directory = String::new();
        let parts = file.path.split('/').collect::<Vec<_>>();
        for (i, part) in parts.iter().enumerate() {
            directories
                .entry(directory.clone())
                .or_default()
                .insert((*part).into(), i + 1 < parts.len());
            if !directory.is_empty() {
                directory.push('/');
            }
            directory.push_str(part);
        }
    }
    for (directory, expected) in directories {
        check()?;
        let mut actual = BTreeMap::new();
        for entry in sftp.read_dir(format!("{root}/{directory}")).await? {
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            ensure!(
                !name.is_empty()
                    && !name.contains(['/', '\\'])
                    && (entry.file_type().is_file() || entry.file_type().is_dir()),
                "unsafe remote inventory entry"
            );
            ensure!(
                actual.len() < expected.len()
                    && actual.insert(name, entry.file_type().is_dir()).is_none(),
                "extra or duplicate remote inventory entry"
            );
        }
        ensure!(actual == expected, "remote directory inventory mismatch");
    }
    for file in files {
        check()?;
        let mut remote = sftp.open(format!("{root}/{}", file.path)).await?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 65536];
        let mut total = 0;
        loop {
            let n = remote.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            total += n as u64;
            ensure!(total <= file.size, "remote stage grew before promotion");
            hash.update(&buffer[..n]);
        }
        ensure!(
            total == file.size && format!("{:x}", hash.finalize()) == file.sha256,
            "remote stage changed before promotion"
        );
        remote.shutdown().await?;
    }
    Ok(())
}

async fn sftp_inner(
    pack: &Path,
    id: &str,
    options: &SftpOptions,
    check: impl Fn() -> Result<()>,
    check_chunk: impl Fn() -> Result<()>,
    record: impl Fn(&str, &str) -> Result<()>,
) -> Result<Value> {
    let start = Instant::now();
    let files = inventory(pack, id)?;
    let (authority, path) = options
        .target
        .split_once(":/")
        .context("SFTP target must be user@host[:port]:/source/path")?;
    let (user, address) = authority
        .split_once('@')
        .context("SFTP target requires user@host")?;
    ensure!(
        !user.is_empty()
            && !address.is_empty()
            && !user.contains([':', '/', '@'])
            && !address.contains(['/', '@']),
        "invalid SFTP user or host"
    );
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().context("invalid SFTP port")?),
        None => (address, 22),
    };
    let source = normalize_remote(&format!("/{path}"))?;
    let staging = normalize_remote(&options.staging)?;
    outside(&source, &staging)?;
    let identity = match &options.identity {
        Some(path) => path.clone(),
        None => home()?.join(".ssh/id_ed25519"),
    };
    let key = russh::keys::load_secret_key(&identity, None).context("cannot load identity: Phase 0 requires a valid, unencrypted private key; encrypted keys/passphrases are not supported")?;
    let handler = PinnedHost {
        host: format!("{host}:{port}"),
        file: match &options.known_hosts {
            Some(path) => path.clone(),
            None => default_known_hosts()?,
        },
    };
    let config = russh::client::Config {
        inactivity_timeout: Some(Duration::from_secs(120)),
        ..Default::default()
    };
    let mut session = russh::client::connect(Arc::new(config), (host, port), handler).await?;
    let algorithm = session.best_supported_rsa_hash().await?.flatten();
    ensure!(
        session
            .authenticate_publickey(
                user,
                russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), algorithm)
            )
            .await?
            .success(),
        "SFTP public-key authentication failed"
    );
    let channel = session.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    let sftp = russh_sftp::client::SftpSession::new(channel.into_stream()).await?;
    // Resolve remote symlinks too: lexical checks alone cannot detect an alias into source.
    let source = normalize_remote(&sftp.canonicalize(source).await?)?;
    let staging = normalize_remote(&sftp.canonicalize(staging).await?)?;
    outside(&source, &staging)?;
    let parent = format!("{}/vz", source.trim_end_matches('/'));
    if !sftp.try_exists(&parent).await? {
        sftp.create_dir(&parent).await?;
    }
    ensure!(
        normalize_remote(&sftp.canonicalize(&parent).await?)? == parent,
        "source/vz must not be a symlink"
    );
    let destination = format!("{parent}/{id}");
    ensure!(
        !sftp.try_exists(&destination).await?,
        "export destination already exists"
    );
    let stage = format!("{}/{}", staging.trim_end_matches('/'), partial_name(id));
    let destination_url = format!("sftp://{user}@{host}:{port}{destination}");
    check()?;
    sftp.create_dir(&stage).await?;
    let mut promotion_attempted = false;
    let result = async {
    for file in &files {
        check()?;
        let mut directory = stage.clone();
        let parts = file.path.split('/').collect::<Vec<_>>();
        for part in &parts[..parts.len() - 1] {
            directory.push('/');
            directory.push_str(part);
            if !sftp.try_exists(&directory).await? {
                sftp.create_dir(&directory).await?;
            }
        }
        let target = format!("{stage}/{}", file.path);
        let mut input = File::open(pack.join(&file.path))?;
        let mut remote = sftp.create(&target).await?;
        let mut buffer = vec![0; 65536];
        loop {
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            check_chunk()?;
            remote.write_all(&buffer[..n]).await?;
        }
        remote.shutdown().await?;
        ensure!(
            sftp.metadata(&target).await?.size == Some(file.size),
            "remote size mismatch: {}",
            file.path
        );
        let mut remote = sftp.open(&target).await?;
        let mut hash = Sha256::new();
        loop {
            let n = remote.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        ensure!(
            format!("{:x}", hash.finalize()) == file.sha256,
            "remote hash mismatch: {}",
            file.path
        );
        remote.shutdown().await?;
    }
    // SFTP v3 RENAME must fail if the destination exists; do not use posix-rename
    // extensions, which overwrite an existing destination.
    verify_remote(&sftp, &stage, &files, &check).await?;
    record(&destination_url, &stage)?;
        check()?;
        promotion_attempted = true;
    if let Err(error) = sftp.rename(&stage, &destination).await {
        // Only a status reply explicitly rejects RENAME. All other variants can
        // represent a lost reply after the server committed publication.
        if matches!(error, russh_sftp::client::error::Error::Status(_)) {
            return Err(anyhow::Error::new(error).context("atomic SFTP rename failed (possibly cross-device); nothing was copied into the source; choose staging on the source filesystem"));
        }
        return Err(PublicationOutcomeUnknown {
            destination: destination_url,
            source: source.clone(),
            staging: staging.clone(),
            id: id.into(),
            cause: error,
        }
        .into());
    }
    verify_remote(&sftp, &destination, &files, &check).await.map_err(|error| crate::review_transfer::uncertain(&destination_url, error))?;
    Ok(report(id, "sftp", &files, destination_url, start))
    }.await;
    if result.is_err() && !promotion_attempted {
        // No recursive remote deletion: remove only the exact files and
        // directories created in this job's random incomplete staging path.
        let mut directories = std::collections::BTreeSet::new();
        for file in &files {
            let _ = sftp.remove_file(format!("{stage}/{}", file.path)).await;
            let mut components = file.path.split('/').collect::<Vec<_>>();
            components.pop();
            while !components.is_empty() {
                directories.insert(format!("{stage}/{}", components.join("/")));
                components.pop();
            }
        }
        for path in directories.into_iter().rev() {
            let _ = sftp.remove_dir(path).await;
        }
        let _ = sftp.remove_dir(&stage).await;
    }
    let _ = sftp.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::folder_rename_error;
    use std::io::{Error, ErrorKind};

    #[test]
    fn rename_diagnostics_distinguish_cross_device_from_other_failures() {
        let cross_device = folder_rename_error(&Error::from(ErrorKind::CrossesDevices));
        assert!(cross_device.contains("cross-device"));
        let ordinary = folder_rename_error(&Error::from(ErrorKind::PermissionDenied));
        assert!(!ordinary.contains("cross-device"));
        assert!(ordinary.contains("the pack is in staging"));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn unsupported_exclusive_rename_has_actionable_diagnostic() {
        #[cfg(target_os = "macos")]
        let codes = [45, 22]; // ENOTSUP, EINVAL
        #[cfg(target_os = "linux")]
        let codes = [95, 22, 38]; // ENOTSUP, EINVAL, ENOSYS
        for code in codes {
            let message = folder_rename_error(&Error::from_raw_os_error(code));
            assert!(message.contains("does not support an exclusive (no-replace) rename"));
            assert!(message.contains("nothing was copied into the source"));
            assert!(message.contains("the pack is in staging"));
            assert!(!message.contains("cross-device"));
        }
    }
}

#[cfg(test)]
#[path = "export_tests/folder_export.rs"]
mod folder_regressions;
#[cfg(test)]
#[path = "export_tests/sftp_export.rs"]
mod sftp_regressions;

#[cfg(test)]
#[path = "export_tests/common/mod.rs"]
mod regression_common;

#[allow(clippy::too_many_arguments)]
fn stage_estate_zip(
    root: &Path,
    staging_parent: &Path,
    artifact: &Path,
    validate_stage: impl FnOnce(&Path) -> Result<()>,
    check: &dyn Fn() -> Result<()>,
) -> Result<(tempfile::TempDir, std::path::PathBuf)> {
    use std::io::{Read, Write};

    check_folder_staging(root, staging_parent, same_filesystem)?;
    let stage = tempfile::Builder::new()
        .prefix(".estate-")
        .tempdir_in(staging_parent)?;
    let work = stage.path().join("payload");
    crate::review_store::private_directory(&work)?;
    validate_stage(&work)?;
    let staged_zip = work.join(crate::estate_pack::ZIP_NAME);
    let mut output = crate::review_store::private_file(&staged_zip)?;
    let mut input = fs::File::open(artifact)?;
    let mut buffer = [0; 65536];
    loop {
        check()?;
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
    }
    output.sync_all()?;
    Ok((stage, staged_zip))
}

pub(crate) fn estate_folder(
    guard: &crate::review_store::PackReview<'_>,
    current: &crate::review_store::CurrentReview,
    artifact: &Path,
    expected: &crate::review::StagedArtifact,
    root: &Path,
    gateway: bool,
    scope: Option<&str>,
) -> Result<Value> {
    use crate::{
        review_store::{EstateDestinationCollision, EstateTransferState},
        review_transfer::{estate_destination, estate_readback, uncertain},
    };

    vz_core::estate_inventory::validate_root_path(root)?;
    let root = root.canonicalize()?;
    guard.estate_destination_root(current, &root)?;
    let destination = estate_destination(&root, current.pack_id);
    let route = if gateway { "gateway" } else { "package" };
    let destination_key = format!(
        "{route}:{}",
        destination
            .to_str()
            .context("Destination path must be UTF-8")?
    );
    ensure!(
        scope.is_none_or(|scope| scope == format!("{route}:{}", root.display())),
        "Destination differs from the recorded disclosure scope"
    );
    let parent = destination.parent().context("Estate destination parent")?;
    let vz = parent.parent().context("Estate layout parent")?;
    let check = || guard.check_policy();
    let stage_copy = || {
        let private = guard.estate_staging_root();
        let same_volume = same_filesystem(&root, private)?;
        let staging_parent = if same_volume {
            private
        } else {
            root.parent().context(
                "Choose a destination subfolder with a writable parent on the same filesystem",
            )?
        };
        let stage = stage_estate_zip(
            &root,
            staging_parent,
            artifact,
            |work| {
                if !same_volume {
                    guard.estate_destination_root(current, work)?;
                }
                Ok(())
            },
            &check,
        );
        let stage = if same_volume {
            stage?
        } else {
            stage.context("Cross-volume estate staging requires a destination subfolder with a writable parent on the same filesystem")?
        };
        estate_readback(&stage.1, expected, &check)?;
        Ok::<_, anyhow::Error>(stage)
    };
    let mut fresh_stage = None;
    let (intent, state) = guard.estate_intent(current, &destination_key, || {
        ensure!(
            fs::symlink_metadata(&destination)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
            "Estate destination already exists or cannot be inspected"
        );
        fresh_stage = Some(stage_copy()?);
        Ok(())
    })?;
    let complete = state == EstateTransferState::Complete;
    let result = (|| {
        for directory in [vz, parent] {
            check()?;
            if !directory.try_exists()? {
                ensure!(
                    !complete,
                    "Previously verified estate destination is missing"
                );
                match fs::create_dir(directory) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
            }
            ensure!(
                fs::symlink_metadata(directory)?.is_dir(),
                "Estate destination directories must not be symbolic links"
            );
        }
        vz_core::estate_inventory::validate_root_path(parent)?;
        let occupied = match fs::symlink_metadata(&destination) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        if occupied && state == EstateTransferState::Fresh {
            guard.estate_reject_collision(&intent)?;
        }
        if !occupied {
            ensure!(!complete, "Previously verified estate ZIP is missing");
            ensure!(
                fs::read_dir(parent)?.next().is_none(),
                "Estate destination contains unexpected members"
            );
            let (_stage, staged_zip) = match fresh_stage {
                Some(stage) => stage,
                None => stage_copy()?,
            };
            ensure!(
                same_filesystem(parent, &staged_zip)?,
                "Estate destination and staging are on different filesystems"
            );
            guard.check_accepted(current)?;
            vz_core::estate_inventory::validate_root_path(parent)?;
            // The paired root first sees these bytes at exclusive promotion.
            match publish_folder(&staged_zip, &destination) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    guard.estate_reject_collision(&intent)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        #[cfg(unix)]
        for directory in [parent, vz, root.as_path()] {
            fs::File::open(directory)?.sync_all()?;
        }
        vz_core::estate_inventory::validate_root_path(parent)?;
        let entries = fs::read_dir(parent)?.collect::<std::io::Result<Vec<_>>>()?;
        ensure!(
            entries.len() == 1 && entries[0].file_name() == crate::estate_pack::ZIP_NAME,
            "Estate destination contains unexpected members"
        );
        estate_readback(&destination, expected, &check)?;
        let receipt = serde_json::json!({
            "destination": destination_key,
            "pack_id": current.pack_id,
            "files": [expected],
        });
        guard.estate_completed(&intent, &receipt)?;
        Ok(receipt)
    })();
    result.map_err(|error| {
        if error.is::<EstateDestinationCollision>() {
            error
        } else {
            uncertain(&destination_key, error)
        }
    })
}

#[cfg(all(test, unix))]
#[test]
fn estate_gateway_interrupted_copy_stays_outside_paired_root() {
    use std::{cell::Cell, process::Command, time::Duration};

    const CHILD: &str = "VZ_ESTATE_COPY_TEST_DIRECTORY";
    if let Some(base) = std::env::var_os(CHILD) {
        let base = std::path::PathBuf::from(base);
        let chunks = Cell::new(0);
        stage_estate_zip(
            &base.join("gateway"),
            &base,
            &base.join("fixture.zip"),
            |_| Ok(()),
            &|| {
                if chunks.replace(chunks.get() + 1) == 1 {
                    fs::write(base.join("first-chunk-copied"), [])?;
                    loop {
                        std::thread::park();
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        panic!("child completed without pausing mid-copy");
    }

    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let gateway = base.join("gateway");
    fs::create_dir(&gateway).unwrap();
    let artifact = base.join("fixture.zip");
    let bytes = vec![b'x'; 200_000];
    fs::write(&artifact, &bytes).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "export::estate_gateway_interrupted_copy_stays_outside_paired_root",
        ])
        .env(CHILD, &base)
        .spawn()
        .unwrap();
    let result = (|| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !base.join("first-chunk-copied").try_exists()? && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        ensure!(
            base.join("first-chunk-copied").try_exists()?,
            "copy fixture never paused"
        );
        child.kill()?;
        Ok::<_, anyhow::Error>(())
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    result.unwrap();
    assert!(!status.success());
    assert_eq!(fs::read_dir(&gateway).unwrap().count(), 0);
    let orphan = walkdir::WalkDir::new(&base)
        .into_iter()
        .map(|entry| entry.unwrap())
        .find(|entry| entry.file_name() == crate::estate_pack::ZIP_NAME)
        .unwrap();
    assert_eq!(orphan.metadata().unwrap().len(), 65536);

    let pack_id = uuid::Uuid::new_v4();
    let destination = crate::review_transfer::estate_destination(&gateway, pack_id);
    let (_stage, staged_zip) =
        stage_estate_zip(&gateway, &base, &artifact, |_| Ok(()), &|| Ok(())).unwrap();
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    publish_folder(&staged_zip, &destination).unwrap();
    let files: Vec<_> = walkdir::WalkDir::new(&gateway)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .collect();
    assert_eq!(files, vec![destination.clone()]);
    assert_eq!(fs::read(destination).unwrap(), bytes);
}

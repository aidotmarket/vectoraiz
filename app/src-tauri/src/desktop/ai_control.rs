use super::pii;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, ErrorKind},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::UnixStream as Probe,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager, Runtime};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{oneshot, watch, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use vz_core::estate_inventory::open_inventory_source;
use vz_pack::pii_scrub::{
    catalog::{Catalog, Change, Page},
    cleaned_outputs, handoff, DatasetSummary, PiiScrubPolicy, PiiScrubPreview,
    ScrubProvenanceReceipt,
};

const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const SESSION: Duration = Duration::from_secs(7200);
const PENDING: Duration = Duration::from_secs(300);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const ACTION_TIMEOUT: Duration = Duration::from_secs(1800);
const EVENT: &str = "ai-control-state";

type Reply = Result<Value, (u16, &'static str)>;
const BAD: (u16, &str) = (400, "invalid_request");
const UNAUTHORIZED: (u16, &str) = (401, "authorization_required");
const CONFLICT: (u16, &str) = (409, "busy");
const UNVERIFIED: (u16, &str) = (409, "unverified_index");
const MISSING: (u16, &str) = (404, "not_found");

struct Socket {
    path: PathBuf,
    identity: (u64, u64),
    _lock: File,
}

fn identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

impl Socket {
    fn bind(path: &Path) -> io::Result<(Self, UnixListener)> {
        let dir = path.parent().unwrap();
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.mode() & 0o777 != 0o700 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        // Serialize stale-socket checks and binding across app instances.
        let lock = File::open(dir)?;
        lock.try_lock().map_err(io::Error::from)?;
        match fs::symlink_metadata(path) {
            Ok(old) => {
                if !old.file_type().is_socket() || old.uid() != meta.uid() {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                if !matches!(Probe::connect(path), Err(e) if e.kind() == ErrorKind::ConnectionRefused)
                    || identity(&fs::symlink_metadata(path)?) != identity(&old)
                {
                    return Err(ErrorKind::AddrInUse.into());
                }
                fs::remove_file(path)?;
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        let socket = Self {
            path: path.into(),
            identity: identity(&fs::symlink_metadata(path)?),
            _lock: lock,
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok((socket, listener))
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| identity(&m) == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct Request {
    method: String,
    path: String,
    bearer: String,
    body: Vec<u8>,
}

async fn read_request(stream: &mut UnixStream) -> Result<Request, (u16, &'static str)> {
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0; 4096];
    let end = loop {
        let n = stream.read(&mut chunk).await.map_err(|_| BAD)?;
        if n == 0 {
            return Err(BAD);
        }
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buffer.windows(4).position(|s| s == b"\r\n\r\n") {
            if pos + 4 > MAX_HEADER {
                return Err((431, "headers_too_large"));
            }
            break pos + 4;
        }
        if buffer.len() >= MAX_HEADER {
            return Err((431, "headers_too_large"));
        }
    };
    let mut lines = std::str::from_utf8(&buffer[..end - 4])
        .map_err(|_| BAD)?
        .split("\r\n");
    let mut first = lines.next().ok_or(BAD)?.split(' ');
    let method = first.next().ok_or(BAD)?.to_owned();
    let path = first.next().ok_or(BAD)?.to_owned();
    if first.next() != Some("HTTP/1.1")
        || first.next().is_some()
        || !path.starts_with('/')
        || !path.bytes().all(|c| c.is_ascii_graphic())
    {
        return Err(BAD);
    }
    let mut length = None;
    let mut auth = None;
    for line in lines {
        let (key, value) = line.split_once(':').ok_or(BAD)?;
        if key.is_empty()
            || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || value.contains(['\r', '\n', '\0'])
        {
            return Err(BAD);
        }
        let value = value.trim();
        if key.eq_ignore_ascii_case("content-length") {
            if length.is_some() || !value.bytes().all(|c| c.is_ascii_digit()) {
                return Err(BAD);
            }
            length = Some(value.parse::<usize>().map_err(|_| BAD)?);
        } else if key.eq_ignore_ascii_case("authorization") {
            if auth.is_some() {
                return Err(BAD);
            }
            auth = Some(value.strip_prefix("Bearer ").unwrap_or_default().to_owned());
        } else if key.eq_ignore_ascii_case("transfer-encoding")
            || key.eq_ignore_ascii_case("origin")
        {
            // Reject ambiguous framing and browser-originated local requests.
            return Err(BAD);
        }
    }
    let length = length.unwrap_or_default();
    if length > MAX_BODY {
        return Err((413, "body_too_large"));
    }
    if buffer.len() - end > length || (method == "GET" && length != 0) {
        return Err(BAD);
    }
    let mut body = buffer.split_off(end);
    let received = body.len();
    body.resize(length, 0);
    stream
        .read_exact(&mut body[received..])
        .await
        .map_err(|_| BAD)?;
    Ok(Request {
        method,
        path,
        bearer: auth.unwrap_or_default(),
        body,
    })
}

async fn write_reply(stream: &mut UnixStream, reply: Reply) -> io::Result<()> {
    let (status, value) = match reply {
        Ok(value) => (200, value),
        Err((code, message)) => (code, json!({"error":message})),
    };
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let bytes = serde_json::to_vec(&value)?;
    let header = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", bytes.len());
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&bytes).await?;
    stream.shutdown().await
}

#[derive(Serialize, Clone)]
struct PreviewSummary {
    preview_id: String,
    files_scanned: u64,
    files_skipped: u64,
    datasets: Vec<DatasetSummary>,
    detected_columns: Vec<ColumnSummary>,
    entity_counts: std::collections::BTreeMap<String, u64>,
    warnings: Vec<&'static str>,
}

#[derive(Serialize, Clone)]
struct ColumnSummary {
    column_key: String,
    file_kind: String,
    entity_counts: std::collections::BTreeMap<String, u64>,
    action: vz_pack::pii_scrub::Action,
}

impl From<&PiiScrubPreview> for PreviewSummary {
    fn from(preview: &PiiScrubPreview) -> Self {
        Self {
            preview_id: preview.preview_id.clone(),
            files_scanned: preview.files_scanned,
            files_skipped: preview.files_skipped,
            datasets: preview.datasets.clone(),
            detected_columns: preview
                .detected_columns
                .iter()
                .map(|column| ColumnSummary {
                    column_key: column.column_key.clone(),
                    file_kind: column.file_kind.clone(),
                    entity_counts: column.entity_counts.clone(),
                    action: column.action,
                })
                .collect(),
            entity_counts: preview.entity_counts.clone(),
            warnings: preview
                .warnings
                .iter()
                .map(|warning| {
                    if warning.ends_with("is kept unchanged and excluded from readback.") {
                        "A kept column is excluded from readback."
                    } else {
                        "Review the warning in Prepare Data."
                    }
                })
                .collect(),
        }
    }
}

#[derive(Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    view: String,
    #[serde(default)]
    data_tab: String,
    #[serde(default)]
    settings_tab: String,
    #[serde(default)]
    publish: PublishState,
    selected_sources: Vec<PathBuf>,
    output_folder: Option<PathBuf>,
    policy: PiiScrubPolicy,
    files: Option<FileSummary>,
    #[serde(skip_serializing)]
    preview_id: Option<String>,
    #[serde(skip_deserializing)]
    preview: Option<PreviewSummary>,
    receipt: Option<ScrubProvenanceReceipt>,
    library: Library,
    models: Models,
}

#[derive(Deserialize, Serialize, Clone)]
struct FileSummary {
    total_files: u64,
    total_bytes: u64,
    truncated: bool,
}

#[derive(Deserialize, Serialize, Clone, Default)]
struct Library {
    indexed_folder: Option<PathBuf>,
    indexing: bool,
}

#[derive(Deserialize, Serialize, Clone, Default)]
struct Models {
    ready: bool,
    downloading: bool,
    answer_ready: bool,
    #[serde(default)]
    search_model_verified: bool,
    #[serde(default)]
    answer_state: String,
    #[serde(default)]
    needs_reindex: bool,
}

#[derive(Deserialize, Serialize, Clone, Default)]
#[serde(deny_unknown_fields)]
struct PublishState {
    listing_preview: bool,
    estate_preview: bool,
    reason: String,
    draft: Option<PublishDraft>,
}

#[derive(Deserialize, Serialize, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
struct PublishDraft {
    title: String,
    brief: String,
    description: String,
    category: String,
    tags: String,
}

impl PublishDraft {
    fn merge(&self, mut fields: serde_json::Map<String, Value>) -> Result<Self, ControlError> {
        for (key, value) in &mut fields {
            let max = match key.as_str() {
                "title" => 255,
                "brief" => 4000,
                "description" => 10000,
                "category" => 200,
                "tags" => 1000,
                _ => return Err(BAD),
            };
            let text = value.as_str().ok_or(BAD)?;
            if text.encode_utf16().count() > max {
                return Err(BAD);
            }
            let multiline = matches!(key.as_str(), "brief" | "description");
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            *value = Value::String(
                text.chars()
                    .map(|c| {
                        if multiline && c == '\n' {
                            c
                        } else {
                            safe_char(c)
                        }
                    })
                    .collect(),
            );
        }
        let mut draft = json!(self);
        draft.as_object_mut().unwrap().extend(fields);
        serde_json::from_value(draft).map_err(|_| BAD)
    }
}

fn unsafe_text_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn safe_char(c: char) -> char {
    if unsafe_text_char(c) {
        ' '
    } else {
        c
    }
}

fn same_folder(left: &str, right: &str) -> bool {
    fn normalize(path: &str) -> &str {
        path.strip_prefix("\\\\?\\")
            .unwrap_or(path)
            .trim_end_matches('/')
    }
    normalize(left) == normalize(right)
}

fn verified_index(home: &Path, data: &Path, expected: Option<&str>) -> bool {
    let Ok(_fence) = vz_core::active_index::existing_selection_fence(data) else {
        return false;
    };
    let root = vz_core::active_index::resolve(data);
    !vz_core::active_index::needs_pointer_repair(data)
        && validate_verified_index_at_root(home, &root, expected).is_some()
}

pub(super) fn validate_verified_index_at_root(
    home: &Path,
    root: &Path,
    expected: Option<&str>,
) -> Option<()> {
    use vz_core::storage::State;
    let selected = State::review_selected_folder(root).ok()??;
    let binding: cleaned_outputs::VerifiedExport =
        serde_json::from_str(&State::read_verified_export(root)?).ok()?;
    let folder = selected.to_str()?;
    if !same_folder(folder, binding.output_folder.to_str()?)
        || expected.is_some_and(|path| !same_folder(folder, path))
        || cleaned_outputs::verified_export_for_folder(home, &selected)? != binding
        || !Catalog::open(home)
            .ok()?
            .latest_run_matches_binding(&binding)
            .ok()?
    {
        return None;
    }
    Some(())
}

impl Snapshot {
    fn library_summary(&self, home: &Path, data: &Path, path: &str) -> Reply {
        let outputs =
            cleaned_outputs::list(home).map_err(|_| (500, "cleaned_outputs_unavailable"))?;
        let verified = verified_index(
            home,
            data,
            self.library
                .indexed_folder
                .as_deref()
                .and_then(Path::to_str),
        );
        let publish = &self.publish;
        if path == "/v1/publish/readiness" {
            return Ok(json!({
                "listing_preview_enabled": publish.listing_preview,
                "estate_preview_enabled": publish.estate_preview,
                "reason": publish.reason,
                "indexed_folder_verified_clean": verified,
                "cleaned_outputs_count": outputs.len(),
                "draft": publish.draft,
                "user_click_required": true,
                "external_publish_supported": false,
            }));
        }
        let (runs, attention) = Catalog::open(home)
            .and_then(|db| db.ai_stage_counts())
            .map_err(|_| (500, "catalog_unavailable"))?;
        Ok(json!({
            "raw": {
                "selected_sources_count": self.selected_sources.len(),
                "total_files": self.files.as_ref().map_or(0, |files| files.total_files),
                "total_bytes": self.files.as_ref().map_or(0, |files| files.total_bytes),
            },
            "fixed": {
                "cleaned_outputs_count": outputs.len(),
                "existing_outputs_count": outputs.iter().filter(|output| output.exists).count(),
                "verified_clean_outputs_count": outputs.iter().filter(|output| output.exists && output.batch.eligible_for_ai_search()).count(),
                "catalog_runs_count": runs,
                "needs_attention_recorded_count": attention,
            },
            "published": {
                "indexed_folder_configured": self.library.indexed_folder.is_some(),
                "indexed_folder_verified_clean": verified,
                "needs_reindex": self.models.needs_reindex,
                "listing_preview_enabled": publish.listing_preview,
                "listing_reason": publish.reason,
            },
        }))
    }
}

#[derive(Clone, Serialize)]
struct Pending {
    request_id: String,
    agent_name: String,
    summary: String,
}

struct Secret([u8; 64]);

impl Secret {
    fn generate() -> Option<Self> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).ok()?;
        let mut secret = Self([0; 64]);
        let hex = b"0123456789abcdef";
        for (pair, byte) in secret.0.chunks_exact_mut(2).zip(bytes) {
            pair[0] = hex[(byte >> 4) as usize];
            pair[1] = hex[(byte & 15) as usize];
        }
        bytes.fill(0);
        std::hint::black_box(&bytes);
        Some(secret)
    }

    fn matches(&self, token: &str) -> bool {
        if token.len() != self.0.len() {
            return false;
        }
        let mut diff = 0;
        for (a, b) in self.0.iter().zip(token.bytes()) {
            diff |= std::hint::black_box(a ^ b);
        }
        std::hint::black_box(diff) == 0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&self.0);
    }
}

enum Decision {
    Pending,
    Denied,
    Approved(Secret),
}

struct Authorization {
    request: Pending,
    decision: Decision,
    expires: Instant,
}

struct Action {
    id: String,
    payload: Value,
    scrub_agent: Option<String>,
    sender: oneshot::Sender<Reply>,
}

#[derive(Default)]
struct Inner {
    socket: Option<Socket>,
    data: PathBuf,
    stop: CancellationToken,
    private: Vec<PathBuf>,
    auth: Option<Authorization>,
    activity: VecDeque<String>,
    action: Option<Action>,
    snapshot: Snapshot,
    emit: Option<Arc<dyn Fn(Value) + Send + Sync>>,
    changed: watch::Sender<u64>,
}

#[derive(Clone, Default)]
pub(super) struct AiControlState(Arc<Mutex<Inner>>);

impl Inner {
    fn status(&self) -> Value {
        let pending = self
            .auth
            .as_ref()
            .filter(|a| matches!(a.decision, Decision::Pending));
        let agent = self
            .auth
            .as_ref()
            .filter(|a| matches!(a.decision, Decision::Approved(_)));
        json!({
            "enabled": self.socket.is_some(),
            "pending_request": pending.map(|a| &a.request),
            "agent_name": agent.map(|a| &a.request.agent_name),
            "activity": self.activity,
            "explanation": self.activity.back(),
            "action_id": self.action.as_ref().map(|a| &a.id),
            "action": self.action.as_ref().map(|a| &a.payload),
        })
    }

    fn publish(&self) {
        self.changed.send_modify(|n| *n += 1);
        if let Some(emit) = &self.emit {
            emit(self.status());
        }
    }

    fn expire(&mut self) {
        if self
            .auth
            .as_ref()
            .is_some_and(|a| a.expires <= Instant::now())
        {
            self.auth = None;
            self.activity.clear();
            self.action = None;
            self.publish();
        }
    }

    fn authorized(&self, bearer: &str) -> bool {
        matches!(&self.auth, Some(Authorization {decision: Decision::Approved(secret), ..}) if secret.matches(bearer))
    }

    fn identity(&self) -> Result<(PathBuf, String), (u16, &'static str)> {
        let home = self
            .socket
            .as_ref()
            .and_then(|s| s.path.parent())
            .and_then(Path::parent)
            .ok_or(MISSING)?;
        let name = self
            .auth
            .as_ref()
            .ok_or(UNAUTHORIZED)?
            .request
            .agent_name
            .clone();
        Ok((home.to_owned(), name))
    }

    fn stop(&mut self) {
        self.stop.cancel();
        self.socket = None;
        self.auth = None;
        self.action = None;
        self.activity.clear();
        self.publish();
        self.emit = None;
    }
}

impl AiControlState {
    fn start(
        &self,
        path: &Path,
        data: PathBuf,
        private: Vec<PathBuf>,
        emit: impl Fn(Value) + Send + Sync + 'static,
    ) -> io::Result<Value> {
        let mut inner = self.0.lock().unwrap();
        if inner.socket.is_none() {
            let (socket, listener) = Socket::bind(path)?;
            inner.socket = Some(socket);
            inner.data = data;
            inner.private = private;
            inner.stop = CancellationToken::new();
            inner.emit = Some(Arc::new(emit));
            let state = self.clone();
            let stop = inner.stop.clone();
            tokio::spawn(async move { state.serve(listener, stop).await });
        }
        inner.publish();
        Ok(inner.status())
    }

    pub(super) fn scrub_agent(&self, id: &str) -> Option<String> {
        let mut inner = self.0.lock().unwrap();
        inner.expire();
        inner
            .action
            .as_mut()
            .filter(|action| action.id == id)?
            .scrub_agent
            .take()
    }

    pub(super) fn stop(&self) {
        self.0.lock().unwrap().stop();
    }

    async fn serve(&self, listener: UnixListener, stop: CancellationToken) {
        let slots = Arc::new(Semaphore::new(16));
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = tick.tick() => self.0.lock().unwrap().expire(),
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else {
                        if !stop.is_cancelled() { self.stop(); }
                        break;
                    };
                    let Ok(slot) = slots.clone().try_acquire_owned() else { continue; };
                    let state = self.clone();
                    let stop = stop.clone();
                    tokio::spawn(async move {
                        let _slot = slot;
                        let response = match timeout(IO_TIMEOUT, read_request(&mut stream)).await {
                            Ok(Ok(req)) => state.route(req, &stop).await,
                            Ok(Err(err)) => Err(err),
                            Err(_) => Err((408, "read_timeout")),
                        };
                        let _ = timeout(IO_TIMEOUT, write_reply(&mut stream, response)).await;
                    });
                }
            }
        }
    }

    fn respond(&self, id: &str, allow: bool) -> Result<Value, String> {
        let mut inner = self.0.lock().unwrap();
        inner.expire();
        let auth = inner
            .auth
            .as_mut()
            .filter(|a| a.request.request_id == id && matches!(a.decision, Decision::Pending))
            .ok_or("authorization_not_pending")?;
        if allow {
            auth.decision = Decision::Approved(Secret::generate().ok_or("randomness_unavailable")?);
            auth.expires = Instant::now() + SESSION;
        } else {
            auth.decision = Decision::Denied;
        }
        inner.publish();
        Ok(inner.status())
    }

    async fn poll(&self, id: &str, wait: bool, stop: &CancellationToken) -> Reply {
        let mut changed = self.0.lock().unwrap().changed.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
        loop {
            {
                let mut inner = self.0.lock().unwrap();
                inner.expire();
                if stop.is_cancelled() {
                    return Err(MISSING);
                }
                let auth = inner
                    .auth
                    .as_ref()
                    .filter(|a| a.request.request_id == id)
                    .ok_or(MISSING)?;
                match &auth.decision {
                    Decision::Denied => return Ok(json!({"status":"denied"})),
                    Decision::Approved(secret) => {
                        return Ok(
                            json!({"status":"approved","token":std::str::from_utf8(&secret.0).unwrap()}),
                        )
                    }
                    Decision::Pending if !wait => return Ok(json!({"status":"pending"})),
                    Decision::Pending => (),
                }
            }
            if tokio::time::timeout_at(deadline, changed.changed())
                .await
                .is_err()
            {
                return Ok(json!({"status":"pending"}));
            }
        }
    }

    async fn read_authorized(
        &self,
        bearer: &str,
        stop: &CancellationToken,
        read: impl FnOnce() -> Reply + Send + 'static,
    ) -> Reply {
        let result = tokio::task::spawn_blocking(read).await;
        let mut inner = self.0.lock().unwrap();
        inner.expire();
        if stop.is_cancelled() || !inner.authorized(bearer) {
            return Err(UNAUTHORIZED);
        }
        result.map_err(|_| (500, "catalog_unavailable"))?
    }

    async fn route(&self, req: Request, stop: &CancellationToken) -> Reply {
        if stop.is_cancelled() {
            return Err(UNAUTHORIZED);
        }
        let path = req.path.as_str();
        if req.method == "GET" {
            if let Some(id) = path.strip_prefix("/v1/authorize/") {
                let (id, wait) = id
                    .strip_suffix("?wait=true")
                    .map_or((id, false), |s| (s, true));
                return self.poll(id, wait, stop).await;
            }
        }
        if let Some(route) = path.strip_prefix("/v1/catalog/") {
            let (home, agent) = {
                let mut inner = self.0.lock().unwrap();
                inner.expire();
                if stop.is_cancelled() || !inner.authorized(&req.bearer) {
                    return Err(UNAUTHORIZED);
                }
                if req.method != "GET" {
                    let (home, agent) = inner.identity()?;
                    return catalog_request(&home, &agent, &req, route);
                }
                inner.identity()?
            };
            // File history may touch a slow or disconnected volume. Keep the
            // socket revocable throughout the read and check the grant again.
            let request_path = route.to_owned();
            let bearer = req.bearer.clone();
            return self
                .read_authorized(&bearer, stop, move || {
                    catalog_request(&home, &agent, &req, &request_path)
                })
                .await;
        }
        if req.method == "GET"
            && matches!(
                path,
                "/v1/state" | "/v1/library/stages" | "/v1/publish/readiness"
            )
        {
            let (home, agent, snapshot, activity, data) = {
                let mut inner = self.0.lock().unwrap();
                inner.expire();
                if stop.is_cancelled() || !inner.authorized(&req.bearer) {
                    return Err(UNAUTHORIZED);
                }
                let (home, agent) = inner.identity()?;
                (
                    home,
                    agent,
                    inner.snapshot.clone(),
                    inner.activity.clone(),
                    inner.data.clone(),
                )
            };
            let path = req.path.clone();
            return self
                .read_authorized(&req.bearer, stop, move || {
                    if path != "/v1/state" {
                        return snapshot.library_summary(&home, &data, &path);
                    }
                    let mut state = json!(snapshot);
                    state["agent_name"] = json!(agent);
                    state["activity"] = json!(activity);
                    state["cleaned_outputs"] = json!(cleaned_outputs::summary(&home)
                        .map_err(|_| (500, "cleaned_outputs_unavailable"))?);
                    Ok(state)
                })
                .await;
        }
        let (private, snapshot, home, data) = {
            let mut inner = self.0.lock().unwrap();
            if stop.is_cancelled() {
                return Err(UNAUTHORIZED);
            }
            inner.expire();
            match (req.method.as_str(), path) {
                ("GET", "/v1/guide") => {
                    return Ok(json!({
                        "socket_path": "~/.vectoraiz/control.sock",
                        "guide_markdown": handoff::markdown(),
                    }));
                }
                ("POST", "/v1/authorize") => {
                    if inner
                        .auth
                        .as_ref()
                        .is_some_and(|a| !matches!(a.decision, Decision::Denied))
                    {
                        return Err(CONFLICT);
                    }
                    let request: Authorize = serde_json::from_slice(&req.body).map_err(|_| BAD)?;
                    let id = uuid::Uuid::new_v4().to_string();
                    inner.auth = Some(Authorization {
                        request: Pending {
                            request_id: id.clone(),
                            agent_name: clean_text(&request.agent_name, 64)?,
                            summary: clean_text(&request.summary, 500)?,
                        },
                        decision: Decision::Pending,
                        expires: Instant::now() + PENDING,
                    });
                    inner.publish();
                    return Ok(json!({"request_id":id,"status":"pending"}));
                }
                _ => (),
            }
            if !inner.authorized(&req.bearer) {
                return Err(UNAUTHORIZED);
            }
            match (req.method.as_str(), path) {
                ("GET", "/v1/settings/models") => {
                    let mut models = json!(inner.snapshot.models);
                    models["install_guidance"] =
                        json!("Open Settings -> Install Models to install models.");
                    models["ai_download_supported"] = json!(false);
                    return Ok(models);
                }
                ("POST", "/v1/disconnect") => {
                    inner.stop();
                    return Ok(json!({"disconnected":true}));
                }
                ("POST", _) => (),
                _ => return Err((405, "method_not_allowed")),
            }
            if inner.action.is_some() {
                return Err(CONFLICT);
            }
            (
                inner.private.clone(),
                inner.snapshot.clone(),
                inner.identity()?.0,
                inner.data.clone(),
            )
        };
        let mut body: serde_json::Map<String, Value> =
            serde_json::from_slice(&req.body).map_err(|_| BAD)?;
        let explanation = body.remove("explanation").ok_or(BAD)?;
        let explanation = clean_text(explanation.as_str().ok_or(BAD)?, 500)?;
        let payload = match path {
            "/v1/navigate" => {
                let view = body.remove("view").ok_or(BAD)?;
                if body.keys().any(|key| key != "tab") {
                    return Err(BAD);
                }
                let view = match view.as_str() {
                    Some("Prepare Data" | "Home" | "Clean data") => "Prepare Data",
                    Some("Manage Data" | "Library") => "Manage Data",
                    Some("Published Data") => "Published Data",
                    Some("Search" | "Ask") => "Search",
                    Some("Connect to My AI" | "AI apps") => "Connect to My AI",
                    Some("Settings") => "Settings",
                    _ => return Err(BAD),
                };
                let mut action = json!({"kind":"navigate","view":view});
                if let Some(tab) = body.remove("tab") {
                    match (view, tab.as_str()) {
                        ("Manage Data", Some("Raw" | "Fixed" | "Published"))
                        | (
                            "Settings",
                            Some(
                                "Install Models"
                                | "Prerequisites & Connections"
                                | "General & About",
                            ),
                        ) => (),
                        _ => return Err(BAD),
                    }
                    action["tab"] = tab;
                }
                action
            }
            "/v1/sources" => {
                let input: Sources =
                    serde_json::from_value(Value::Object(body)).map_err(|_| BAD)?;
                let output = input
                    .output_folder
                    .or_else(|| snapshot.output_folder.clone());
                let (sources, output) = tokio::task::spawn_blocking(move || {
                    resolve_sources(&private, input.sources, output)
                })
                .await
                .map_err(|_| (500, "resolution_failed"))??;
                json!({"kind":"sources","sources":sources,"output_folder":output})
            }
            "/v1/policy" => {
                if body.is_empty() {
                    return Err(BAD);
                }
                let mut policy = json!(snapshot.policy);
                policy.as_object_mut().unwrap().extend(body);
                let policy: PiiScrubPolicy = serde_json::from_value(policy).map_err(|_| BAD)?;
                handoff::validate_policy(&policy).map_err(|_| BAD)?;
                json!({"kind":"policy","policy":policy})
            }
            "/v1/publish/draft" => {
                let draft = snapshot
                    .publish
                    .draft
                    .clone()
                    .unwrap_or_default()
                    .merge(body)?;
                json!({"kind":"publish_draft","draft":draft})
            }
            "/v1/search" | "/v1/library/search" => {
                let query = body.remove("query").ok_or(BAD)?;
                let query = clean_text(query.as_str().ok_or(BAD)?, 2000)?;
                if !body.is_empty() {
                    return Err(BAD);
                }
                let index = snapshot.library.indexed_folder.clone().ok_or(UNVERIFIED)?;
                let expected = index.clone();
                self.read_authorized(&req.bearer, stop, move || {
                    verified_index(&home, &data, Some(expected.to_str().ok_or(UNVERIFIED)?))
                        .then_some(Value::Null)
                        .ok_or(UNVERIFIED)
                })
                .await?;
                json!({"kind":"search","query":query,"indexed_folder":index})
            }
            "/v1/preview" | "/v1/scrub" | "/v1/library/index" => {
                if !body.is_empty() {
                    return Err(BAD);
                }
                if path == "/v1/scrub" && snapshot.preview.is_none() {
                    return Err((409, "preview_required"));
                }
                if path == "/v1/preview"
                    && (snapshot.selected_sources.is_empty() || snapshot.output_folder.is_none())
                {
                    return Err((409, "sources_and_output_required"));
                }
                json!({"kind":path.rsplit('/').next().unwrap()})
            }
            _ => return Err(MISSING),
        };
        // Recheck the grant after filesystem validation. Disconnect can run while paths are being resolved.
        let (id, receiver) = {
            let mut inner = self.0.lock().unwrap();
            inner.expire();
            if stop.is_cancelled() || !inner.authorized(&req.bearer) {
                return Err(UNAUTHORIZED);
            }
            if inner.action.is_some() {
                return Err(CONFLICT);
            }
            if payload["kind"] == "search"
                && inner.snapshot.library.indexed_folder != snapshot.library.indexed_folder
            {
                return Err(UNVERIFIED);
            }
            if payload["kind"] == "publish_draft"
                && inner.snapshot.publish.draft != snapshot.publish.draft
            {
                return Err(CONFLICT);
            }
            let id = uuid::Uuid::new_v4().to_string();
            let (home, agent) = inner.identity()?;
            // Allocate the scrub run ID at dispatch so its explanation survives
            // cancellation or a disconnect before the worker starts.
            let scrub = path == "/v1/scrub";
            let folder = payload["indexed_folder"]
                .as_str()
                .map(Path::new)
                .or_else(|| payload["output_folder"].as_str().map(Path::new))
                .or(snapshot.output_folder.as_deref())
                .unwrap_or(&home);
            let (kind, key) = if scrub {
                ("run", id.as_str())
            } else {
                ("folder", folder.to_str().ok_or(BAD)?)
            };
            Catalog::open(&home)
                .and_then(|mut db| db.ai_action(&agent, kind, key, &explanation, None))
                .map_err(|_| (500, "catalog_unavailable"))?;
            let scrub_agent = scrub.then_some(agent);
            let (sender, receiver) = oneshot::channel();
            inner.action = Some(Action {
                id: id.clone(),
                payload,
                scrub_agent,
                sender,
            });
            inner.activity.push_back(explanation);
            if inner.activity.len() > 20 {
                inner.activity.pop_front();
            }
            inner.publish();
            (id, receiver)
        };
        let limit = match path {
            "/v1/preview" | "/v1/scrub" | "/v1/library/index" | "/v1/sources" => ACTION_TIMEOUT,
            _ => Duration::from_secs(30),
        };
        match timeout(limit, receiver).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(UNAUTHORIZED),
            Err(_) => {
                let mut inner = self.0.lock().unwrap();
                if inner.action.as_ref().is_some_and(|a| a.id == id) {
                    inner.action = None;
                    inner.publish();
                }
                Err((504, "action_timeout"))
            }
        }
    }

    fn finish(
        &self,
        id: &str,
        snapshot: Snapshot,
        result: Option<Value>,
        error: Option<String>,
    ) -> Result<(), String> {
        let mut inner = self.0.lock().unwrap();
        inner.expire();
        if inner.action.as_ref().is_none_or(|a| a.id != id) {
            return Err("action_expired".into());
        }
        let action = inner.action.take().unwrap();
        inner.snapshot = snapshot;
        let snap = &inner.snapshot;
        let reply = if let Some(error) = error {
            let code = match error.as_str() {
                "busy" => "busy",
                "select_sources" => "select_sources",
                "source_listing_failed" => "source_listing_failed",
                "replacement_confirmation_required" => "replacement_confirmation_required",
                "model_unavailable" => "model_unavailable",
                "index_failed" => "index_failed",
                "search_failed" => "search_failed",
                "unverified_index" => "unverified_index",
                "preview_failed" => "preview_failed",
                "scrub_failed" => "scrub_failed",
                _ => "action_failed",
            };
            Err((409, code))
        } else {
            match action.payload["kind"].as_str().unwrap() {
                "navigate" => {
                    let mut reply = json!({"view":snap.view});
                    if action.payload.get("tab").is_some() {
                        reply["tab"] = json!(if snap.view == "Manage Data" {
                            &snap.data_tab
                        } else {
                            &snap.settings_tab
                        });
                    }
                    Ok(reply)
                }
                "publish_draft" => Ok(json!({
                    "draft": snap.publish.draft,
                    "user_click_required": true,
                    "external_publish_supported": false,
                })),
                "sources" => Ok(json!({"files":snap.files})),
                "policy" => Ok(json!({"policy":snap.policy})),
                "preview" => snap
                    .preview
                    .as_ref()
                    .map(|p| json!(p))
                    .ok_or((409, "preview_failed")),
                "scrub" => snap
                    .receipt
                    .as_ref()
                    .filter(|r| {
                        r.status == "done"
                            && r.zero_leak_readback_passed
                            && r.remaining_leaks_count == 0
                    })
                    .map(|r| json!(r))
                    .ok_or((409, "verification_failed")),
                "index" => result.ok_or((409, "library_operation_failed")),
                "search"
                    if action.payload["indexed_folder"] != json!(snap.library.indexed_folder) =>
                {
                    Err(UNVERIFIED)
                }
                "search" => search_reply(result),
                _ => Err(BAD),
            }
        };
        inner.publish();
        let _ = action.sender.send(reply);
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Annotation {
    target_kind: String,
    target_key: String,
    explanation: String,
}

fn search_reply(result: Option<Value>) -> Reply {
    let failed = (409, "search_failed");
    let report = result.ok_or(failed)?;
    let hits = report["hits"]
        .as_array()
        .ok_or(failed)?
        .iter()
        .map(|hit| {
            let chunk = &hit["chunk"];
            json!({"chunk": {
            "chunk_id": chunk["chunk_id"], "doc_id": chunk["doc_id"],
            "page": chunk["page"], "text": chunk["text"],
        }, "score": hit["score"]})
        })
        .collect::<Vec<_>>();
    // File names and unavailable document paths are UI-only.
    Ok(json!({"hits": hits, "unavailable": [], "lexical_degraded": report["lexical_degraded"]}))
}

fn catalog_request(home: &Path, agent: &str, req: &Request, route: &str) -> Reply {
    let mut db = Catalog::open(home).map_err(|_| (500, "catalog_unavailable"))?;
    let (path, query) = route.split_once('?').unwrap_or((route, ""));
    let mut fields = serde_json::Map::new();
    if req.method == "GET" {
        let url = tauri::Url::parse(&format!("http://localhost/?{query}")).map_err(|_| BAD)?;
        for (key, value) in url.query_pairs() {
            let item = match key.as_ref() {
                "offset" | "limit" => json!(value.parse::<usize>().map_err(|_| BAD)?),
                _ => json!(value),
            };
            if fields.insert(key.into_owned(), item).is_some() {
                return Err(BAD);
            }
        }
    }
    let result = match (req.method.as_str(), path) {
        ("GET", "runs") => {
            let page = serde_json::from_value(Value::Object(fields)).map_err(|_| BAD)?;
            db.runs_redacted(&page).map(|runs| json!({"runs":runs}))
        }
        ("GET", "files" | "attention") => {
            let run = fields.remove("run_id");
            let filter = fields.remove("filter");
            if path == "attention" && filter.is_some() {
                return Err(BAD);
            }
            let page: Page = serde_json::from_value(Value::Object(fields)).map_err(|_| BAD)?;
            let filter = if path == "attention" {
                Some("needs_attention")
            } else {
                filter.as_ref().and_then(Value::as_str)
            };
            db.files_redacted(run.as_ref().and_then(Value::as_str), filter, &page)
                .map(|files| json!({"files":files}))
        }
        ("GET", "history") => {
            let key = fields.remove("key").ok_or(BAD)?;
            if !fields.is_empty() {
                return Err(BAD);
            }
            db.history(key.as_str().ok_or(BAD)?)
        }
        ("POST", "notes" | "tags") if query.is_empty() => {
            let mut body: serde_json::Map<String, Value> =
                serde_json::from_slice(&req.body).map_err(|_| BAD)?;
            let text = body
                .remove(if path == "notes" { "body" } else { "tag" })
                .ok_or(BAD)?;
            let text = text.as_str().ok_or(BAD)?;
            let change = if path == "notes" {
                Change::Note(
                    text,
                    body.remove("supersedes_id")
                        .map(|v| v.as_i64().ok_or(BAD))
                        .transpose()?,
                )
            } else {
                Change::Tag(
                    text,
                    body.remove("remove")
                        .map(|v| v.as_bool().ok_or(BAD))
                        .transpose()?
                        .unwrap_or_default(),
                )
            };
            let target: Annotation =
                serde_json::from_value(Value::Object(body)).map_err(|_| BAD)?;
            let explanation = clean_text(&target.explanation, 500)?;
            db.ai_action(
                agent,
                &target.target_kind,
                &target.target_key,
                &explanation,
                Some(change),
            )
        }
        _ => return Err(MISSING),
    };
    let mut result = result.map_err(|_| BAD)?;
    // Keep catalog identifiers and recorded status without returning source names.
    for collection in ["runs", "files", "notes", "tags"] {
        if let Some(rows) = result.get_mut(collection).and_then(Value::as_array_mut) {
            for row in rows {
                let fields = row.as_object_mut().ok_or(BAD)?;
                for key in [
                    "source_path",
                    "output_path",
                    "output_dir",
                    "source_roots_json",
                ] {
                    fields.remove(key);
                }
                if fields
                    .get("target_kind")
                    .is_some_and(|kind| kind == "folder")
                {
                    fields.remove("target_key");
                }
            }
        }
    }
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Authorize {
    agent_name: String,
    summary: String,
}

fn clean_text(value: &str, max: usize) -> Result<String, (u16, &'static str)> {
    if value.chars().count() > max {
        return Err(BAD);
    }
    let text = value
        .chars()
        .map(safe_char)
        .collect::<String>()
        .trim()
        .to_owned();
    if text.is_empty() {
        return Err(BAD);
    }
    Ok(text)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sources {
    sources: Vec<PathBuf>,
    output_folder: Option<PathBuf>,
}

type ResolvedSources = (Vec<PathBuf>, Option<PathBuf>);
type ControlError = (u16, &'static str);

fn resolve_sources(
    private: &[PathBuf],
    mut sources: Vec<PathBuf>,
    output: Option<PathBuf>,
) -> Result<ResolvedSources, ControlError> {
    let invalid = (400, "invalid_source_selection");
    if sources.is_empty() || sources.len() > 1024 {
        return Err(invalid);
    }
    if let Some(path) = output.as_ref() {
        sources.push(path.clone());
    }
    for path in &sources {
        // Canonicalization alone would silently follow links in the submitted path.
        open_inventory_source(path, path.is_dir(), None).map_err(|_| invalid)?;
        if private.iter().any(|dir| dir.starts_with(path)) {
            return Err(invalid);
        }
    }
    let mut resolved =
        pii::resolve_paths(private, sources, Some(output.is_some())).map_err(|code| {
            (
                400,
                match code.as_str() {
                    "output_not_empty" => "output_not_empty",
                    "output_overlap" => "output_overlap",
                    "private_storage" => "private_storage",
                    _ => "invalid_source_selection",
                },
            )
        })?;
    if !resolved.rejected.is_empty() {
        return Err(invalid);
    }
    let output = output.and_then(|_| resolved.resolved.pop());
    let mut sorted = resolved.resolved.clone();
    sorted.sort();
    if sorted.windows(2).any(|p| p[1].starts_with(&p[0])) {
        return Err(invalid);
    }
    Ok((resolved.resolved, output))
}

#[tauri::command]
pub(super) async fn ai_control_start<R: Runtime>(
    app: tauri::AppHandle<R>,
    selected_sources: Vec<PathBuf>,
    output_folder: Option<PathBuf>,
) -> Result<Value, String> {
    let guide = pii::pii_prepare_ai_handoff(app.clone()).await?;
    let dir = guide.guide_path.parent().ok_or("ai_guide_unavailable")?;
    let path = dir.join("control.sock");
    let mut private = pii::private_paths(&app)?;
    private.push(dir.to_owned());
    let control = app.state::<AiControlState>();
    {
        let mut inner = control.0.lock().unwrap();
        if inner.socket.is_none() {
            inner.snapshot = Snapshot::default();
            inner.snapshot.selected_sources = selected_sources;
            inner.snapshot.output_folder = output_folder;
        }
    }
    let handle = app.clone();
    let state = control
        .start(&path, super::data_root(&app)?, private, move |status| {
            let _ = handle.emit_to("main", EVENT, status);
        })
        .map_err(|_| "ai_control_socket_unavailable")?;
    Ok(
        json!({"socket_path":path,"guide_path":guide.guide_path,"prompt":handoff::LIVE_PROMPT,
        "guide_markdown":guide.guide_markdown,"state":state}),
    )
}

#[tauri::command]
pub(super) fn ai_control_status(control: tauri::State<'_, AiControlState>) -> Value {
    let mut inner = control.0.lock().unwrap();
    inner.expire();
    inner.status()
}

#[tauri::command]
pub(super) fn ai_control_respond(
    control: tauri::State<'_, AiControlState>,
    request_id: String,
    allow: bool,
) -> Result<Value, String> {
    control.respond(&request_id, allow)
}

#[tauri::command]
pub(super) fn ai_control_disconnect(control: tauri::State<'_, AiControlState>) {
    control.stop();
}

impl Snapshot {
    fn load_preview(&mut self, jobs: &pii::PiiJobs) {
        self.preview = self
            .preview_id
            .take()
            .and_then(|id| jobs.with_preview(&id, |preview| PreviewSummary::from(preview)));
    }
}

#[tauri::command]
pub(super) fn ai_control_sync_state(
    control: tauri::State<'_, AiControlState>,
    jobs: tauri::State<'_, pii::PiiJobs>,
    mut snapshot: Snapshot,
) {
    snapshot.load_preview(&jobs);
    control.0.lock().unwrap().snapshot = snapshot;
}

#[tauri::command]
pub(super) fn ai_control_action_result(
    control: tauri::State<'_, AiControlState>,
    jobs: tauri::State<'_, pii::PiiJobs>,
    action_id: String,
    mut snapshot: Snapshot,
    result: Option<Value>,
    error: Option<String>,
) -> Result<(), String> {
    snapshot.load_preview(&jobs);
    control.finish(&action_id, snapshot, result, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    struct Fixture {
        state: AiControlState,
        path: PathBuf,
        home: PathBuf,
        _temp: TempDir,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.state.stop();
        }
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().canonicalize().unwrap();
            let guide = handoff::prepare(&home).unwrap();
            let dir = guide.guide_path.parent().unwrap();
            let path = dir.join("control.sock");
            let state = AiControlState::default();
            state
                .start(&path, home.join("data"), vec![dir.to_owned()], |_| {})
                .unwrap();
            Self {
                state,
                path,
                home,
                _temp: temp,
            }
        }

        async fn exchange(&self, request: &str) -> (u16, Value) {
            let mut socket = UnixStream::connect(&self.path).await.unwrap();
            socket.write_all(request.as_bytes()).await.unwrap();
            let mut response = Vec::new();
            timeout(Duration::from_secs(5), socket.read_to_end(&mut response))
                .await
                .unwrap()
                .unwrap();
            let response = String::from_utf8(response).unwrap();
            let (header, bytes) = response.split_once("\r\n\r\n").unwrap();
            assert!(header.contains("Connection: close"));
            assert!(header.contains(&format!("Content-Length: {}", bytes.len())));
            (
                header.split(' ').nth(1).unwrap().parse().unwrap(),
                serde_json::from_str(bytes).unwrap(),
            )
        }

        async fn call(&self, path: &str, body: Option<Value>, token: &str) -> (u16, Value) {
            let method = if body.is_some() { "POST" } else { "GET" };
            let body = body.map(|v| v.to_string()).unwrap_or_default();
            self.exchange(&format!("{method} /v1/{path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",body.len())).await
        }

        async fn authorize(&self) -> String {
            let (status, body) = self
                .call(
                    "authorize",
                    Some(json!({"agent_name":"Test","summary":"Preview sample files"})),
                    "",
                )
                .await;
            assert_eq!(status, 200);
            assert_eq!(body["status"], "pending");
            let request = body["request_id"].as_str().unwrap();
            assert_eq!(
                self.state.0.lock().unwrap().status()["pending_request"]["request_id"],
                request
            );
            request.to_owned()
        }

        async fn allow(&self) -> String {
            let id = self.authorize().await;
            let path = format!("authorize/{id}");
            assert_eq!(
                self.call(&path, None, "").await.1,
                json!({"status":"pending"})
            );
            let ui = self.state.respond(&id, true).unwrap();
            assert_eq!(ui["agent_name"], "Test");
            assert!(ui.get("token").is_none());
            let (status, approved) = self.call(&path, None, "").await;
            assert_eq!(status, 200);
            assert_eq!(approved["status"], "approved");
            let token = approved["token"].as_str().unwrap();
            assert_eq!(token.len(), 64);
            token.to_owned()
        }
    }

    impl Fixture {
        fn export(&self, id: &str, keep: bool) -> PathBuf {
            let mut policy = PiiScrubPolicy::default();
            if keep {
                policy
                    .column_actions
                    .insert("Name".into(), vz_pack::pii_scrub::Action::Keep);
            }
            self.export_at(id, &self.home.join(id), policy)
        }

        fn export_at(&self, id: &str, output: &Path, policy: PiiScrubPolicy) -> PathBuf {
            let (roots, receipt) = self.run_export(id, output, policy);
            cleaned_outputs::record(&self.home, id, output.to_owned(), roots, &receipt).unwrap();
            output.to_owned()
        }

        fn run_export(
            &self,
            id: &str,
            output: &Path,
            policy: PiiScrubPolicy,
        ) -> (Vec<String>, ScrubProvenanceReceipt) {
            let input = self.home.join("private.xlsx");
            vz_pack::pii_scrub::fixtures::xlsx(&input, ["Name", "Jane Doe", "John Smith"]);
            if output.exists() {
                fs::remove_dir_all(output).unwrap();
            }
            let allowlist_count = policy.allowlist_terms.len() as u64;
            let plan = vz_pack::pii_scrub::preview(&[input], output, policy, &[]).unwrap();
            let roots = plan.preview.resolved_source_roots.clone();
            let receipt = plan.run_catalogued(
                &self.home,
                id.into(),
                None,
                &Default::default(),
                &mut |_| {},
            );
            assert_eq!(receipt.status, "done");
            assert_eq!(receipt.allowlist_terms_count, Some(allowlist_count));
            (roots, receipt)
        }

        fn data(&self) -> PathBuf {
            self.home.join("data")
        }

        fn engines() -> vz_core::engine::Engines {
            let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            vz_core::engine::Engines::load_embedding(
                &repo.join(".assets"),
                &repo.join("spike/fixtures/models.json"),
                true,
            )
            .unwrap()
        }

        async fn index(&self, folder: &Path) -> usize {
            let engines = Self::engines();
            let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.assets");
            let verified = crate::desktop_pipeline::catalog_gate(&self.home, folder).unwrap();
            let progress = crate::desktop_pipeline::index_command(
                &self.data(),
                folder,
                &engines,
                &assets,
                |_| {},
                &Default::default(),
                None,
                vec![],
                verified,
            )
            .await
            .unwrap();
            self.state.0.lock().unwrap().snapshot.library.indexed_folder = Some(folder.to_owned());
            progress.completed
        }

        fn root(&self) -> PathBuf {
            vz_core::active_index::resolve(&self.data())
        }

        fn local_text(&self) -> String {
            vz_core::storage::State::review_documents(&self.root())
                .unwrap()
                .into_iter()
                .flat_map(|doc| doc.chunks)
                .map(|chunk| chunk.text)
                .collect()
        }

        async fn assert_denied(&self, token: &str) {
            for path in ["search", "library/search"] {
                let body = json!({"query":"Jane Doe","explanation":"Find reports"});
                assert_eq!(
                    self.call(path, Some(body), token).await,
                    (409, json!({"error":"unverified_index"}))
                );
                assert!(self.state.0.lock().unwrap().action.is_none());
            }
            let stages = self.call("library/stages", None, token).await.1;
            assert_eq!(stages["published"]["indexed_folder_verified_clean"], false);
            let readiness = self.call("publish/readiness", None, token).await.1;
            assert_eq!(readiness["indexed_folder_verified_clean"], false);
        }

        fn search(&self, folder: &str) -> Result<Value, String> {
            tokio::task::block_in_place(|| {
                let engines = Self::engines();
                super::super::pipeline_search_blocking(
                    &self.data(),
                    "reports",
                    Some((self.home.clone(), folder)),
                    || {
                        assert!(vz_core::active_index::selection_fence(&self.data(), true).is_err());
                        Ok(&engines)
                    },
                )
            })
        }

        async fn assert_clean(&self, token: &str) {
            for path in ["search", "library/search"] {
                let body = json!({"query":"reports","explanation":"Find reports"});
                let reply = self
                    .action(path, token, body, |action, _| {
                        Some(
                            self.search(action["indexed_folder"].as_str().unwrap())
                                .unwrap(),
                        )
                    })
                    .await;
                let text: String = reply["hits"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|hit| hit["chunk"]["text"].as_str().unwrap())
                    .collect();
                assert!(text.contains("[PERSON_"), "{text}");
                assert!(!text.contains("Jane Doe") && !text.contains("John Smith"));
            }
        }

        async fn action(
            &self,
            path: &str,
            token: &str,
            body: Value,
            ack: impl FnOnce(&Value, &mut Snapshot) -> Option<Value>,
        ) -> Value {
            let mut changed = self.state.0.lock().unwrap().changed.subscribe();
            let request = self.call(path, Some(body), token);
            let finish = async {
                changed.changed().await.unwrap();
                let (status, mut snapshot) = {
                    let inner = self.state.0.lock().unwrap();
                    (inner.status(), inner.snapshot.clone())
                };
                let result = ack(&status["action"], &mut snapshot);
                self.state
                    .finish(
                        status["action_id"].as_str().unwrap(),
                        snapshot,
                        result,
                        None,
                    )
                    .unwrap();
            };
            let ((code, reply), ()) = tokio::join!(request, finish);
            assert_eq!(code, 200, "{reply}");
            reply
        }
    }

    #[tokio::test]
    async fn navigation_validates_tabs_after_normalization() {
        let f = Fixture::new();
        let token = f.allow().await;
        for (view, tab) in [
            ("Library", "Raw"),
            ("Manage Data", "Fixed"),
            ("Manage Data", "Published"),
            ("Settings", "Install Models"),
            ("Settings", "Prerequisites & Connections"),
            ("Settings", "General & About"),
        ] {
            let expected = if view == "Library" {
                "Manage Data"
            } else {
                view
            };
            let reply = f
                .action(
                    "navigate",
                    &token,
                    json!({"view":view,"tab":tab,"explanation":"Switch panels"}),
                    |action, snapshot| {
                        assert_eq!(
                            *action,
                            json!({"kind":"navigate","view":expected,"tab":tab})
                        );
                        snapshot.view = expected.into();
                        if expected == "Settings" {
                            snapshot.settings_tab = tab.into();
                        } else {
                            snapshot.data_tab = tab.into();
                        }
                        None
                    },
                )
                .await;
            assert_eq!(reply, json!({"view":expected,"tab":tab}));
        }
        for (view, tab) in [
            ("Manage Data", json!("Install Models")),
            ("Settings", json!("Raw")),
            ("Settings", json!(null)),
            ("Library", json!("Other")),
            ("Search", json!("Fixed")),
            ("Published Data", json!("Published")),
            ("Home", json!("Raw")),
        ] {
            let body = json!({"view":view,"tab":tab,"explanation":"Switch panels"});
            assert_eq!(
                f.call("navigate", Some(body), &token).await,
                (400, json!({"error":"invalid_request"}))
            );
        }
    }

    #[tokio::test]
    async fn stage_and_readiness_summaries_are_private_and_revocable() {
        let f = Fixture::new();
        for path in ["library/stages", "publish/readiness", "settings/models"] {
            assert_eq!(f.call(path, None, "").await.0, 401);
        }
        assert_eq!(
            f.call("publish/draft", Some(json!({"explanation":"Draft"})), "")
                .await
                .0,
            401
        );
        let token = f.allow().await;
        let clean = f.export("clean", false);
        f.export("excluded", true);
        fs::remove_dir_all(f.export("missing", false)).unwrap();
        f.index(&clean).await;
        {
            let mut inner = f.state.0.lock().unwrap();
            let snap = &mut inner.snapshot;
            snap.selected_sources = vec![f.home.join("private.xlsx")];
            snap.files = Some(FileSummary {
                total_files: 1,
                total_bytes: 25,
                truncated: false,
            });
            snap.library.indexed_folder = Some(clean);
            snap.publish = PublishState {
                listing_preview: true,
                estate_preview: true,
                reason: "Review required".into(),
                draft: None,
            };
            snap.models = Models {
                ready: true,
                downloading: false,
                answer_ready: true,
                search_model_verified: true,
                answer_state: "ready".into(),
                needs_reindex: true,
            };
        }
        assert_eq!(
            f.call("library/stages", None, &token).await,
            (
                200,
                json!({
                    "raw":{"selected_sources_count":1,"total_files":1,"total_bytes":25},
                    "fixed":{"cleaned_outputs_count":3,"existing_outputs_count":2,"verified_clean_outputs_count":1,
                             "catalog_runs_count":3,"needs_attention_recorded_count":1},
                    "published":{"indexed_folder_configured":true,"indexed_folder_verified_clean":true,
                                 "needs_reindex":true,"listing_preview_enabled":true,"listing_reason":"Review required"}
                })
            )
        );
        assert_eq!(
            f.call("publish/readiness", None, &token).await,
            (
                200,
                json!({
                    "listing_preview_enabled":true,"estate_preview_enabled":true,"reason":"Review required",
                    "indexed_folder_verified_clean":true,"cleaned_outputs_count":3,"draft":null,
                    "user_click_required":true,"external_publish_supported":false
                })
            )
        );
        let (code, models) = f.call("settings/models", None, &token).await;
        assert_eq!(code, 200);
        assert!(models["install_guidance"]
            .as_str()
            .unwrap()
            .contains("Settings -> Install Models"));
        assert_eq!(
            models,
            json!({"ready":true,"downloading":false,"answer_ready":true,"search_model_verified":true,
            "answer_state":"ready","needs_reindex":true,"ai_download_supported":false,"install_guidance":models["install_guidance"]})
        );
        let state = f.state.clone();
        let result = f
            .state
            .read_authorized(&token, &CancellationToken::new(), move || {
                state.stop();
                Ok(json!("revoked during read"))
            })
            .await;
        assert_eq!(result, Err(UNAUTHORIZED));
        assert_eq!(
            f.state
                .route(
                    Request {
                        method: "GET".into(),
                        path: "/v1/library/stages".into(),
                        bearer: token,
                        body: vec![]
                    },
                    &CancellationToken::new()
                )
                .await,
            Err(UNAUTHORIZED)
        );
    }

    #[tokio::test]
    async fn search_aliases_require_an_existing_verified_clean_index() {
        let f = Fixture::new();
        let token = f.allow().await;
        let clean = f.export("clean", false);
        let excluded = f.export("excluded", true);
        let missing = f.export("missing", false);
        fs::remove_dir_all(&missing).unwrap();
        f.index(&clean).await;
        let body = json!({"query":"reports","explanation":"Find reports"});
        for path in ["search", "library/search"] {
            assert_eq!(f.call(path, Some(body.clone()), "").await.0, 401);
            for folder in [
                None,
                Some(f.home.clone()),
                Some(missing.clone()),
                Some(excluded.clone()),
            ] {
                f.state.0.lock().unwrap().snapshot.library.indexed_folder = folder;
                assert_eq!(
                    f.call(path, Some(body.clone()), &token).await,
                    (409, json!({"error":"unverified_index"}))
                );
                assert!(f.state.0.lock().unwrap().action.is_none());
            }
            let folder = format!("{}/", clean.display());
            f.state.0.lock().unwrap().snapshot.library.indexed_folder = Some(folder.clone().into());
            let chunk = json!({"doc_id":"doc","chunk_id":"chunk","page":1,"text":"Clean hit"});
            let response = f.action(path, &token, body.clone(), |action, _| {
                assert_eq!(*action, json!({"kind":"search","query":"reports","indexed_folder":folder}));
                Some(json!({"hits":[{"chunk":chunk,"score":1,"file_name":"private.csv"}],"unavailable":["private.csv"],"lexical_degraded":false}))
            }).await;
            assert_eq!(
                response,
                json!({"hits":[{"chunk":chunk,"score":1}],"unavailable":[],"lexical_degraded":false})
            );
            assert_eq!(
                f.state.0.lock().unwrap().activity.back().unwrap(),
                "Find reports"
            );
        }
        assert!(same_folder(r"\\?\C:/clean/", "C:/clean"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_replacement_without_registry_update_revokes_verified_index() {
        let f = Fixture::new();
        let token = f.allow().await;
        let folder = f.export("first", false);
        f.index(&folder).await;
        f.assert_clean(&token).await;
        let stages = f.call("library/stages", None, &token).await.1;
        assert_eq!(stages["published"]["indexed_folder_verified_clean"], true);
        let readiness = f.call("publish/readiness", None, &token).await.1;
        assert_eq!(readiness["indexed_folder_verified_clean"], true);

        let (_, receipt) = f.run_export("second", &folder, Default::default());
        assert!(receipt.zero_leak_readback_passed);
        assert_eq!(
            cleaned_outputs::verified_export_for_folder(&f.home, &folder)
                .unwrap()
                .batch_id,
            "first"
        );
        f.assert_denied(&token).await;
        assert_eq!(
            f.search(folder.to_str().unwrap()).unwrap_err(),
            "unverified_index"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raw_and_replaced_exports_require_reindexing_at_the_same_path() {
        let f = Fixture::new();
        let token = f.allow().await;
        let folder = f.home.join("clean");
        fs::create_dir(&folder).unwrap();
        vz_pack::pii_scrub::fixtures::xlsx(
            &folder.join("private-cleaned.xlsx"),
            ["Name", "Jane Doe", "John Smith"],
        );
        f.index(&folder).await;
        assert!(f.local_text().contains("Jane Doe"));
        f.export("clean", false);
        f.assert_denied(&token).await;
        assert_eq!(
            f.search(folder.to_str().unwrap()).unwrap_err(),
            "unverified_index"
        );
        f.index(&folder).await;
        f.assert_clean(&token).await;

        // Even an identical export has a different run and receipt.
        f.export_at("new-run", &folder, Default::default());
        f.assert_denied(&token).await;
        assert_eq!(
            f.search(folder.to_str().unwrap()).unwrap_err(),
            "unverified_index"
        );
        f.index(&folder).await;
        f.assert_clean(&token).await;

        // A raw reindex of the exact same bytes must clear the old binding.
        vz_core::active_index::reindex(
            &f.data(),
            &folder,
            &Fixture::engines(),
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.assets"),
            |_| {},
            || false,
        )
        .await
        .unwrap();
        assert!(vz_core::storage::State::read_verified_export(&f.root()).is_none());
        f.assert_denied(&token).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kept_and_allowlisted_exports_cannot_authorize_search() {
        let f = Fixture::new();
        let token = f.allow().await;
        let folder = f.export("kept", true);
        f.index(&folder).await;
        assert!(f.local_text().contains("Jane Doe"));
        f.assert_denied(&token).await;
        f.export_at("clean", &folder, Default::default());
        f.assert_denied(&token).await;
        f.index(&folder).await;
        f.assert_clean(&token).await;

        f.export_at(
            "exempt",
            &folder,
            PiiScrubPolicy {
                allowlist_terms: vec!["Jane Doe".into()],
                ..Default::default()
            },
        );
        f.index(&folder).await;
        assert!(f.local_text().contains("Jane Doe"));
        assert!(vz_core::storage::State::read_verified_export(&f.root()).is_none());
        f.assert_denied(&token).await;
        f.export_at("clean-again", &folder, Default::default());
        f.assert_denied(&token).await;
        f.index(&folder).await;
        f.assert_clean(&token).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_metadata_and_locked_selection_fail_closed() {
        use vz_core::{active_index, storage::State};
        let f = Fixture::new();
        let token = f.allow().await;
        let folder = f.export("clean", false);
        f.index(&folder).await;
        let root = f.root();
        let binding = State::read_verified_export(&root).unwrap();
        let metadata: Value = serde_json::from_str(&binding).unwrap();
        assert_eq!(metadata["batch_id"], "clean");
        assert_eq!(metadata["output_folder"], json!(folder));
        assert_eq!(metadata["allowlist_terms_count"], 0);
        let db = State::open(&root).unwrap();
        db.db
            .execute(
                "DELETE FROM index_metadata WHERE key='verified_export_snapshot_bound'",
                [],
            )
            .unwrap();
        drop(db);
        f.assert_denied(&token).await;
        assert_eq!(f.index(&folder).await, 1);
        assert_eq!(State::read_verified_export(&root).unwrap(), binding);
        let registry = f.home.join(".vectoraiz/cleaned-outputs.json");
        let original = fs::read(&registry).unwrap();
        let mut batches: Value = serde_json::from_slice(&original).unwrap();
        for field in ["output_manifest_sha256", "scrub_receipt_sha256"] {
            let mut swapped = batches.clone();
            swapped[0][field] = json!("a".repeat(64));
            fs::write(&registry, swapped.to_string()).unwrap();
            f.assert_denied(&token).await;
        }
        batches[0]
            .as_object_mut()
            .unwrap()
            .remove("allowlist_terms_count");
        fs::write(&registry, batches.to_string()).unwrap();
        f.assert_denied(&token).await;
        fs::write(&registry, original).unwrap();
        let expected = folder.to_str().unwrap();
        assert_eq!(f.search("/wrong").unwrap_err(), "unverified_index");
        assert!(f.search(expected).is_ok());
        let writer = active_index::selection_fence(&f.data(), true).unwrap();
        assert_eq!(f.search(expected).unwrap_err(), "unverified_index");
        f.assert_denied(&token).await;
        drop(writer);
        assert!(f.search(expected).is_ok());
        fs::remove_file(f.data().join("index-selection.lock")).unwrap();
        assert_eq!(f.search(expected).unwrap_err(), "unverified_index");
        f.assert_denied(&token).await;
    }

    #[tokio::test]
    async fn draft_is_sanitized_merged_and_local_only() {
        let f = Fixture::new();
        let token = f.allow().await;
        for body in [
            json!({"title":"missing explanation"}),
            json!({"explanation":" "}),
            json!({"explanation":"x".repeat(501)}),
            json!({"explanation":"Draft","attestation":true}),
            json!({"explanation":"Draft","tags":null}),
        ] {
            assert_eq!(f.call("publish/draft", Some(body), &token).await.0, 400);
        }
        for (field, max) in [
            ("title", 255),
            ("brief", 4000),
            ("description", 10000),
            ("category", 200),
            ("tags", 1000),
        ] {
            let mut body = json!({"explanation":"Draft"});
            body[field] = json!("x".repeat(max + 1));
            assert_eq!(f.call("publish/draft", Some(body), &token).await.0, 400);
        }
        let mut expected = json!({"title":"Re po rts","brief":"First\nSecond\nThird","description":"A\nB C D","category":"","tags":"2026 2027"});
        for body in [
            json!({"title":"Re\u{0}po\u{202e}rts","brief":"First\r\nSecond\rThird","description":"A\nB\tC\u{2066}D","tags":"2026\n2027","explanation":"Prefill"}),
            json!({"brief":"","category":"Data\u{200f}Q\t1","explanation":"Revise"}),
        ] {
            if body["explanation"] == "Revise" {
                expected["brief"] = json!("");
                expected["category"] = json!("Data Q 1");
            }
            let reply = f
                .action("publish/draft", &token, body, |action, snapshot| {
                    assert_eq!(*action, json!({"kind":"publish_draft","draft":expected}));
                    snapshot.publish.draft =
                        Some(serde_json::from_value(action["draft"].clone()).unwrap());
                    snapshot.view = "Published Data".into();
                    None
                })
                .await;
            assert_eq!(
                reply,
                json!({"draft":expected,"user_click_required":true,"external_publish_supported":false})
            );
            assert_eq!(
                f.call("publish/readiness", None, &token).await.1["draft"],
                expected
            );
        }
        assert_eq!(f.state.0.lock().unwrap().activity.back().unwrap(), "Revise");
    }

    #[tokio::test]
    async fn catalog_grant_attribution_and_revocation() {
        let f = Fixture::new();
        let input = f.home.join("uniqueprivatefilename.csv");
        fs::write(&input, "Email\nsecret@example.org\n").unwrap();
        let policy = PiiScrubPolicy {
            column_actions: std::collections::BTreeMap::from([(
                "Email".into(),
                vz_pack::pii_scrub::Action::Keep,
            )]),
            ..Default::default()
        };
        let plan = vz_pack::pii_scrub::preview(&[input], &f.home.join("out"), policy, &[]).unwrap();
        let receipt = plan.run_catalogued(
            &f.home,
            "export".into(),
            None,
            &Default::default(),
            &mut |_| {},
        );
        assert_eq!(receipt.verification_scope, "passed_with_exclusions");
        let mut db = Catalog::open(&f.home).unwrap();
        let id = db.add_note("run", "export", "Human note", None).unwrap();
        assert_eq!(f.call("catalog/runs", None, "").await.0, 401);
        let token = f.allow().await;
        let (status, runs) = f.call("catalog/runs?limit=1", None, &token).await;
        assert_eq!(status, 200);
        assert_eq!(
            runs["runs"][0]["verification_scope"],
            "passed_with_exclusions"
        );
        assert_eq!(runs["runs"][0]["kept_columns_count"], 1);
        let (status, files) = f.call("catalog/files?run_id=export", None, &token).await;
        assert_eq!(status, 200);
        assert_eq!(files["files"][0]["kept_columns_count"], 1);
        assert!(!files.to_string().contains("secret@example.org"));
        assert!(!files.to_string().contains("uniqueprivatefilename"));
        assert!(!runs.to_string().contains("uniqueprivatefilename"));
        for route in ["files", "attention", "runs"] {
            let key = if route == "runs" { "runs" } else { "files" };
            let path = format!("catalog/{route}?search=privatefilename");
            assert_eq!(f.call(&path, None, &token).await.1[key], json!([]));
            let path = format!("catalog/{route}?search=export");
            assert_eq!(
                f.call(&path, None, &token).await.1[key]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
        for key in ["source_sha256", "output_sha256", "id"] {
            let search = &files["files"][0][key];
            let path = format!(
                "catalog/files?search={}",
                search.as_str().unwrap_or(&search.to_string())
            );
            assert_eq!(f.call(&path, None, &token).await.1, files);
        }
        assert_eq!(
            f.call("catalog/attention", None, &token).await.1["files"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let mut note = json!({"target_kind":"run","target_key":"export","body":"Review this"});
        assert_eq!(
            f.call("catalog/notes", Some(note.clone()), &token).await.0,
            400
        );
        note["explanation"] = json!("Record review");
        note["supersedes_id"] = json!(id);
        assert_eq!(
            f.call("catalog/notes", Some(note.clone()), &token).await.0,
            400
        );
        note.as_object_mut().unwrap().remove("supersedes_id");
        assert_eq!(f.call("catalog/notes", Some(note), &token).await.0, 200);
        let tag = json!({"target_kind":"run","target_key":"export","tag":"review","explanation":"Flag for review"});
        assert_eq!(f.call("catalog/tags", Some(tag), &token).await.0, 200);
        let (status, history) = f.call("catalog/history?key=1", None, &token).await;
        assert_eq!(status, 200);
        assert_eq!(history["notes"][0]["body"], "Human note");
        assert_eq!(history["notes"][0]["author"], "user");
        assert_eq!(history["notes"][1]["author"], "ai:Test");
        assert_eq!(history["notes"][2]["body"], "Record review");
        assert_eq!(history["notes"][3]["body"], "Flag for review");
        assert_eq!(history["tags"][0]["author"], "ai:Test");
        assert_eq!(f.call("disconnect", Some(json!({})), &token).await.0, 200);
        assert_eq!(
            f.state
                .route(
                    Request {
                        method: "GET".into(),
                        path: "/v1/catalog/runs".into(),
                        bearer: token,
                        body: vec![]
                    },
                    &CancellationToken::new()
                )
                .await,
            Err(UNAUTHORIZED)
        );
    }

    #[tokio::test]
    async fn cleaned_output_state_exposes_only_live_summary() {
        let f = Fixture::new();
        let token = f.allow().await;
        let input = f.home.join("notes.txt");
        let output = f.home.join("output");
        fs::write(&input, "fixture").unwrap();
        let plan = vz_pack::pii_scrub::preview(&[input], &output, Default::default(), &[]).unwrap();
        let roots = plan.preview.resolved_source_roots.clone();
        let receipt = plan.run("export".into(), &Default::default(), &mut |_| {});
        vz_pack::pii_scrub::cleaned_outputs::record(
            &f.home,
            "export",
            output.clone(),
            roots,
            &receipt,
        )
        .unwrap();
        let (status, state) = f.call("state", None, &token).await;
        assert_eq!(status, 200);
        assert_eq!(
            state["cleaned_outputs"],
            json!([{
                "id": "export", "output_folder": output, "completed_at": receipt.completed_at,
                "files_processed": 1, "policy_mode": receipt.policy_mode, "exists": true,
                "verification_scope": "readback_passed", "kept_columns_count": 0, "allowlist_terms_count": 0
            }])
        );
        fs::remove_dir_all(output).unwrap();
        assert_eq!(
            f.call("state", None, &token).await.1["cleaned_outputs"][0]["exists"],
            false
        );
    }

    #[tokio::test]
    async fn private_socket_guide_and_authentication() {
        let f = Fixture::new();
        assert_eq!(
            fs::metadata(f.path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::metadata(&f.path).unwrap().mode() & 0o777, 0o600);
        assert!(Socket::bind(&f.path).is_err());
        let source = f.home.join("SourceCanary@example.invalid.csv");
        let output = f.home.join("OutputCanary");
        {
            let mut inner = f.state.0.lock().unwrap();
            inner.snapshot.selected_sources = vec![source.clone()];
            inner.snapshot.output_folder = Some(output.clone());
        }
        let (status, guide) = f.call("guide", None, "").await;
        assert_eq!(status, 200);
        assert_eq!(guide["socket_path"], "~/.vectoraiz/control.sock");
        for marker in [
            "SourceCanary",
            "OutputCanary",
            f.home.to_str().unwrap(),
            "cli_path",
        ] {
            assert!(!guide.to_string().contains(marker));
        }
        assert!(guide["guide_markdown"]
            .as_str()
            .unwrap()
            .contains("Ask me four questions"));
        assert_eq!(f.call("state", None, "").await.0, 401);
        assert_eq!(
            f.call("policy", Some(json!({"mode":"category_tags"})), "")
                .await
                .0,
            401
        );
        let token = f.allow().await;
        let state = f.call("state", None, &token).await.1;
        assert_eq!(state["agent_name"], "Test");
        assert_eq!(state["selected_sources"], json!([source]));
        assert_eq!(state["output_folder"], json!(output));
        assert_eq!(f.call("state", None, &"0".repeat(64)).await.0, 401);
        assert_eq!(
            f.call(
                "authorize",
                Some(json!({"agent_name":"Other","summary":"Index"})),
                ""
            )
            .await
            .0,
            409
        );
        assert_eq!(
            f.call("policy", Some(json!({"mode":"category_tags"})), &token)
                .await
                .0,
            400
        );
        assert_eq!(
            f.call(
                "policy",
                Some(json!({"extra":true,"explanation":"Adjust policy"})),
                &token
            )
            .await
            .0,
            400
        );
        assert_eq!(
            f.call("disconnect", Some(json!({})), &token).await.1,
            json!({"disconnected":true})
        );
        assert!(!f.path.exists());
        f.state
            .start(&f.path, f.home.join("data"), vec![], |_| {})
            .unwrap();
        assert_eq!(f.call("state", None, &token).await.0, 401);
        f.state.stop();
        assert!(!f.path.exists());
    }

    #[tokio::test]
    async fn denial_and_expiry_revoke_access() {
        let f = Fixture::new();
        let id = f.authorize().await;
        f.state.respond(&id, false).unwrap();
        assert_eq!(
            f.call(&format!("authorize/{id}?wait=true"), None, "")
                .await
                .1,
            json!({"status":"denied"})
        );
        let token = f.allow().await;
        f.state.0.lock().unwrap().auth.as_mut().unwrap().expires = Instant::now();
        assert_eq!(f.call("state", None, &token).await.0, 401);
        assert!(f.state.0.lock().unwrap().auth.is_none());
        f.authorize().await;
    }

    #[tokio::test]
    async fn rejects_oversized_and_ambiguous_requests() {
        let f = Fixture::new();
        for (headers, code) in [
            ("Content-Length: 1048577", 413),
            ("Content-Length: 1\r\nContent-Length: 1", 400),
            ("Transfer-Encoding: chunked", 400),
            ("Origin: https://example.invalid", 400),
        ] {
            assert_eq!(
                f.exchange(&format!("POST /v1/authorize HTTP/1.1\r\n{headers}\r\n\r\n"))
                    .await
                    .0,
                code
            );
        }
    }

    #[tokio::test]
    async fn rejects_links_private_paths_and_parent_components() {
        let f = Fixture::new();
        let token = f.allow().await;
        let input = f.home.join("input");
        fs::create_dir(&input).unwrap();
        let link = f.home.join("link");
        symlink(&input, &link).unwrap();
        for source in [
            link,
            f.home.join(".vectoraiz"),
            input.join(".."),
            PathBuf::from("relative"),
        ] {
            assert_eq!(
                f.call(
                    "sources",
                    Some(json!({"sources":[source],"explanation":"Select input"})),
                    &token
                )
                .await
                .0,
                400
            );
        }
    }

    #[tokio::test]
    async fn preview_summary_excludes_sample_values() {
        let f = Fixture::new();
        let token = f.allow().await;
        let input = f.home.join("input");
        let output = f.home.join("output");
        fs::create_dir(&input).unwrap();
        fs::create_dir(&output).unwrap();
        let sample = "secret.person@example.invalid";
        fs::write(input.join("test.csv"), format!("Email\n{sample}\n")).unwrap();
        let mut snapshot = Snapshot {
            selected_sources: vec![input.clone()],
            output_folder: Some(output.clone()),
            ..Default::default()
        };
        f.state.0.lock().unwrap().snapshot = snapshot.clone();
        let plan = vz_pack::pii_scrub::preview(&[input], &output, Default::default(), &[]).unwrap();
        assert!(plan
            .preview
            .sample_diffs
            .iter()
            .any(|d| d.before.contains(sample)));
        let mut changed = f.state.0.lock().unwrap().changed.subscribe();
        let reply = f.call(
            "preview",
            Some(json!({"explanation":"Check the data"})),
            &token,
        );
        let acknowledge = async {
            changed.changed().await.unwrap();
            let status = f.state.0.lock().unwrap().status();
            assert_eq!(status["action"]["kind"], "preview");
            snapshot.preview = Some(PreviewSummary::from(&plan.preview));
            f.state
                .finish(status["action_id"].as_str().unwrap(), snapshot, None, None)
                .unwrap();
        };
        let ((code, response), ()) = tokio::join!(reply, acknowledge);
        assert_eq!(code, 200);
        assert_eq!(response["files_scanned"], 1);
        let db = Catalog::open(&f.home).unwrap();
        let plan = vz_pack::pii_scrub::preview(
            &[f.home.join("input")],
            &f.home.join("output"),
            Default::default(),
            &[],
        )
        .unwrap();
        plan.run_catalogued(
            &f.home,
            "export".into(),
            None,
            &Default::default(),
            &mut |_| {},
        );
        let history = db.history("1").unwrap();
        assert_eq!(history["notes"][0]["author"], "ai:Test");
        assert_eq!(history["notes"][0]["body"], "Check the data");
        assert_eq!(response["datasets"][0]["file_kind"], "csv");
        assert!(!response.to_string().contains(sample));
        assert!(!f
            .call("state", None, &token)
            .await
            .1
            .to_string()
            .contains(sample));
    }

    #[tokio::test]
    async fn socket_preview_omits_headings_filenames_and_rows() {
        let f = Fixture::new();
        let token = f.allow().await;
        let input = f.home.join("input");
        let output = f.home.join("output");
        fs::create_dir(&input).unwrap();
        let sample = "HeaderlessCanary@example.invalid";
        fs::write(input.join("SoloCanary.csv"), format!("{sample}\n")).unwrap();
        fs::write(
            input.join("CsvFileCanary.csv"),
            "CsvHeadingCanary@example.invalid\nCsvRowCanary@example.invalid\n",
        )
        .unwrap();
        vz_pack::pii_scrub::fixtures::parquet(
            &input.join("ParquetFileCanary.parquet"),
            "ParquetHeadingCanary@example.invalid",
            "ParquetRowCanary@example.invalid",
        );
        vz_pack::pii_scrub::fixtures::xlsx(
            &input.join("SheetFileCanary.xlsx"),
            [
                "SheetHeadingCanary@example.invalid",
                "SheetRowCanary@example.invalid",
                "Alice Canary",
            ],
        );
        let plan = vz_pack::pii_scrub::preview(
            std::slice::from_ref(&input),
            &output,
            Default::default(),
            &[],
        )
        .unwrap();
        assert_eq!(plan.preview.files_scanned, 4, "{:?}", plan.preview.warnings);
        for heading in [
            sample,
            "CsvHeadingCanary@example.invalid",
            "ParquetHeadingCanary@example.invalid",
            "SheetHeadingCanary@example.invalid",
        ] {
            assert!(
                plan.preview
                    .detected_columns
                    .iter()
                    .any(|c| c.name == heading),
                "{heading}"
            );
        }
        let mut snapshot = Snapshot {
            selected_sources: vec![input],
            output_folder: Some(output),
            ..Default::default()
        };
        f.state.0.lock().unwrap().snapshot = snapshot.clone();
        let mut changed = f.state.0.lock().unwrap().changed.subscribe();
        let reply = f.call(
            "preview",
            Some(json!({"explanation":"Check columns"})),
            &token,
        );
        let acknowledge = async {
            changed.changed().await.unwrap();
            let status = f.state.0.lock().unwrap().status();
            snapshot.preview = Some(PreviewSummary::from(&plan.preview));
            f.state
                .finish(status["action_id"].as_str().unwrap(), snapshot, None, None)
                .unwrap();
        };
        let ((code, response), ()) = tokio::join!(reply, acknowledge);
        assert_eq!(code, 200);
        let state = f.call("state", None, &token).await.1;
        assert_eq!(state["preview"], response);
        for value in [&response, &state] {
            assert!(!value.to_string().contains("Canary"));
            assert!(!value.to_string().contains("example.invalid"));
        }
        for column in response["detected_columns"].as_array().unwrap() {
            assert!(column.get("name").is_none());
            assert_eq!(column["action"], "replace");
            assert_eq!(column["column_key"].as_str().unwrap().len(), 64);
        }
    }

    #[tokio::test]
    async fn navigation_normalizes_legacy_views_and_accepts_business_views() {
        let f = Fixture::new();
        let token = f.allow().await;
        for (name, expected) in [
            ("Home", "Prepare Data"),
            ("Clean data", "Prepare Data"),
            ("Library", "Manage Data"),
            ("Ask", "Search"),
            ("AI apps", "Connect to My AI"),
            ("Prepare Data", "Prepare Data"),
            ("Manage Data", "Manage Data"),
            ("Published Data", "Published Data"),
            ("Search", "Search"),
            ("Connect to My AI", "Connect to My AI"),
            ("Settings", "Settings"),
        ] {
            let mut changed = f.state.0.lock().unwrap().changed.subscribe();
            let request = f.call(
                "navigate",
                Some(json!({"view":name,"explanation":"Change view"})),
                &token,
            );
            let ack = async {
                changed.changed().await.unwrap();
                let status = f.state.0.lock().unwrap().status();
                assert_eq!(status["action"], json!({"kind":"navigate","view":expected}));
                let snapshot = Snapshot {
                    view: expected.into(),
                    ..Default::default()
                };
                f.state
                    .finish(status["action_id"].as_str().unwrap(), snapshot, None, None)
                    .unwrap();
            };
            let ((code, reply), ()) = tokio::join!(request, ack);
            assert_eq!(code, 200);
            assert_eq!(reply["view"], expected);
        }
        let invalid = json!({"view":"Unknown","explanation":"Change view"});
        assert_eq!(f.call("navigate", Some(invalid), &token).await.0, 400);
    }

    #[tokio::test]
    async fn polling_and_action_acknowledgement_are_scoped_to_the_request() {
        let f = Fixture::new();
        let id = f.authorize().await;
        let path = format!("authorize/{id}?wait=true");
        let (approved, ()) = tokio::join!(f.call(&path, None, ""), async {
            tokio::task::yield_now().await;
            f.state.respond(&id, true).unwrap();
        });
        let token = approved.1["token"].as_str().unwrap();
        assert_eq!(f.call("authorize/unrelated", None, "").await.0, 404);
        let mut changed = f.state.0.lock().unwrap().changed.subscribe();
        let request = f.call(
            "policy",
            Some(json!({"mode":"category_tags","explanation":"Use categories"})),
            token,
        );
        let ack = async {
            changed.changed().await.unwrap();
            let status = f.state.0.lock().unwrap().status();
            assert_eq!(status["explanation"], "Use categories");
            assert_eq!(status["action"]["policy"]["neutralize_filenames"], false);
            assert!(f
                .state
                .finish("unrelated", Snapshot::default(), None, None)
                .is_err());
            assert_eq!(
                f.call(
                    "navigate",
                    Some(json!({"view":"Search","explanation":"Go to search"})),
                    token
                )
                .await
                .0,
                409
            );
            let snapshot = Snapshot {
                policy: serde_json::from_value(status["action"]["policy"].clone()).unwrap(),
                ..Default::default()
            };
            f.state
                .finish(status["action_id"].as_str().unwrap(), snapshot, None, None)
                .unwrap();
        };
        let ((code, reply), ()) = tokio::join!(request, ack);
        assert_eq!(code, 200);
        assert_eq!(reply["policy"]["mode"], "category_tags");
        let state = f.call("state", None, token).await.1;
        assert_eq!(state["activity"], json!(["Use categories"]));
        assert_eq!(state["policy"], reply["policy"]);
    }

    #[tokio::test]
    async fn stale_socket_and_non_socket_files() {
        let f = Fixture::new();
        f.state.stop();
        drop(UnixListener::bind(&f.path).unwrap());
        f.state
            .start(&f.path, f.home.join("data"), vec![], |_| {})
            .unwrap();
        f.state.stop();
        fs::write(&f.path, "keep").unwrap();
        assert!(Socket::bind(&f.path).is_err());
        assert_eq!(fs::read_to_string(&f.path).unwrap(), "keep");
    }
}

//! S3 has no directory rename: immutable objects plus one conditional manifest
//! PUT form its completion boundary. Every object is read back before commit.
use crate::review_store::{CurrentReview, NativePackReview};
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use reqwest::{
    blocking::{Client, Response},
    Method,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io::Read, path::Path};

#[derive(Clone)]
struct S3<'a> {
    client: Client,
    endpoint: &'a str,
    bucket: &'a str,
    region: &'a str,
    prefix: String,
    access: String,
    secret: String,
    session: Option<String>,
    cancel: tokio_util::sync::CancellationToken,
}

struct UploadBody {
    bytes: Box<dyn Read + Send>,
    cancel: tokio_util::sync::CancellationToken,
}
impl Read for UploadBody {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "listing transfer cancelled",
            ));
        }
        let size = buffer.len().min(65536);
        self.bytes.read(&mut buffer[..size])
    }
}
impl S3<'_> {
    fn request(&self, method: Method, name: &str, body: &[u8]) -> Result<Response> {
        let hash = vz_core::pipeline::sha256(body);
        let upload = (method == Method::PUT).then(|| {
            (
                Box::new(std::io::Cursor::new(body.to_vec())) as Box<dyn Read + Send>,
                body.len() as u64,
            )
        });
        self.request_bound(method, Some(name), &hash, upload, BTreeMap::new())
    }

    fn request_bound(
        &self,
        method: Method,
        name: Option<&str>,
        hash: &str,
        upload: Option<(Box<dyn Read + Send>, u64)>,
        extra_headers: BTreeMap<&str, String>,
    ) -> Result<Response> {
        let mut url = url::Url::parse(self.endpoint)?;
        ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "endpoint must be an HTTP(S) origin without credentials or query"
        );
        let mut path = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("endpoint cannot be a base"))?;
        path.pop_if_empty().push(self.bucket);
        if let Some(name) = name {
            path.extend(self.prefix.split('/').filter(|s| !s.is_empty()))
                .extend(name.split('/'));
        }
        drop(path);
        if name.is_none() {
            url.query_pairs_mut()
                .append_pair("list-type", "2")
                .append_pair("max-keys", "2")
                .append_pair("prefix", &format!("{}/", self.prefix));
        }
        let host = match url.port() {
            Some(port) => format!("{}:{port}", url.host_str().context("endpoint host")?),
            None => url.host_str().context("endpoint host")?.into(),
        };
        let date = chrono::Utc::now();
        let day = date.format("%Y%m%d").to_string();
        let timestamp = date.format("%Y%m%dT%H%M%SZ").to_string();
        let mut headers = BTreeMap::from([
            ("host", host),
            ("x-amz-content-sha256", hash.to_string()),
            ("x-amz-date", timestamp.clone()),
        ]);
        if method == Method::PUT {
            headers.insert("if-none-match", "*".into());
        }
        if let Some(token) = &self.session {
            headers.insert("x-amz-security-token", token.clone());
        }
        headers.extend(extra_headers);
        let signed = headers.keys().copied().collect::<Vec<_>>().join(";");
        let canonical_headers = headers
            .iter()
            .map(|(k, v)| format!("{k}:{}\n", v.trim()))
            .collect::<String>();
        let canonical = format!(
            "{method}\n{}\n{}\n{canonical_headers}\n{signed}\n{hash}",
            url.path(),
            url.query().unwrap_or("")
        );
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{:x}",
            Sha256::digest(canonical.as_bytes())
        );
        let sign = |key: &[u8], data: &[u8]| {
            let mut h = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts all key lengths");
            h.update(data);
            h.finalize().into_bytes().to_vec()
        };
        let key = sign(format!("AWS4{}", self.secret).as_bytes(), day.as_bytes());
        let key = sign(&key, self.region.as_bytes());
        let key = sign(&key, b"s3");
        let key = sign(&key, b"aws4_request");
        let signature = sign(&key, to_sign.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let mut request = self.client.request(method, url).header("authorization", format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}", self.access));
        if let Some((bytes, size)) = upload {
            request = request.body(reqwest::blocking::Body::sized(
                UploadBody {
                    bytes,
                    cancel: self.cancel.clone(),
                },
                size,
            ));
        }
        for (key, value) in headers {
            request = request.header(key, value);
        }
        Ok(request.send()?)
    }
    fn estate_prefix(&self) -> Result<Vec<BucketEntry>> {
        let response = self.request_bound(
            Method::GET,
            None,
            &vz_core::pipeline::sha256(&[]),
            None,
            BTreeMap::new(),
        )?;
        ensure!(
            response.status().is_success(),
            "Bucket prefix check failed: HTTP {}",
            response.status()
        );
        let mut body = Vec::new();
        response.take(16385).read_to_end(&mut body)?;
        ensure!(
            body.len() <= 16384,
            "Bucket prefix response exceeds the limit"
        );
        let listed: BucketList = quick_xml::de::from_reader(body.as_slice())?;
        ensure!(
            !listed.is_truncated && listed.prefix == format!("{}/", self.prefix),
            "Bucket prefix is incomplete or changed"
        );
        Ok(listed.contents)
    }

    fn readback(&self, name: &str, expected: &[u8]) -> Result<()> {
        let response = self.request(Method::GET, name, &[])?;
        ensure!(
            response.status().is_success(),
            "S3 readback failed: HTTP {}",
            response.status()
        );
        Self::verify_readback(response, expected)
    }
    fn verify_readback(response: Response, expected: &[u8]) -> Result<()> {
        let mut bytes = Vec::new();
        response
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes == expected, "S3 readback mismatch");
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn upload(
    guard: &NativePackReview<'_>,
    current: &CurrentReview,
    payload: &Path,
    endpoint: &str,
    bucket: &str,
    region: &str,
    prefix: &str,
) -> Result<()> {
    guard.check_sanitizer(current)?;
    guard.check_accepted(current)?;
    ensure!(
        prefix == format!("vz/{}", current.pack_id),
        "S3 prefix must be the reviewed pack UUID under vz/"
    );
    let s3 = S3 {
        client: Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(120))
            .build()?,
        endpoint,
        bucket,
        region,
        prefix: prefix.into(),
        access: std::env::var("AWS_ACCESS_KEY_ID").context("AWS_ACCESS_KEY_ID required")?,
        secret: std::env::var("AWS_SECRET_ACCESS_KEY").context("AWS_SECRET_ACCESS_KEY required")?,
        session: std::env::var("AWS_SESSION_TOKEN").ok(),
        cancel: guard.cancellation_token(),
    };
    let mut files = crate::export::inventory(payload, &current.pack_id.to_string())?;
    files.sort_by_key(|f| f.path == "manifest.json");
    let mut intent = None;
    let mut promotion_attempted = false;
    let result = (|| {
        // A repeat of a completed upload has no new promotion boundary or intent.
        // Refuse conflicting manifests before writing any objects. A matching
        // manifest is complete only after all reviewed payload bytes read back.
        guard.check_accepted(current)?;
        let manifest = files
            .iter()
            .find(|f| f.path == "manifest.json")
            .context("missing manifest")?;
        let bytes = std::fs::read(payload.join(&manifest.path))?;
        ensure!(
            bytes.len() as u64 == manifest.size
                && vz_core::pipeline::sha256(&bytes) == manifest.sha256,
            "reviewed payload changed before S3 write"
        );
        let existing = s3.request(Method::GET, "manifest.json", &[])?;
        // Without ListBucket, AWS also returns 403 for a missing key. Treat
        // that as unknown existence; conditional PUTs and readback still fence
        // every object, including the manifest completion boundary.
        if !matches!(
            existing.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::FORBIDDEN
        ) {
            ensure!(
                existing.status().is_success(),
                "S3 manifest check failed: HTTP {}",
                existing.status()
            );
            S3::verify_readback(existing, &bytes)?;
            for file in files.iter().filter(|f| f.path != "manifest.json") {
                guard.check_accepted(current)?;
                let bytes = std::fs::read(payload.join(&file.path))?;
                ensure!(
                    bytes.len() as u64 == file.size
                        && vz_core::pipeline::sha256(&bytes) == file.sha256,
                    "reviewed payload changed before S3 readback"
                );
                s3.readback(&file.path, &bytes)?;
            }
            guard.check_accepted(current)?;
            return guard.resolve_verified_transfers(
                current,
                &format!("{endpoint}/{bucket}/{prefix}"),
                &files,
            );
        }
        for file in &files {
            guard.check_accepted(current)?;
            if file.path == "manifest.json" {
                for payload_file in files.iter().filter(|f| f.path != "manifest.json") {
                    guard.check_accepted(current)?;
                    s3.readback(
                        &payload_file.path,
                        &std::fs::read(payload.join(&payload_file.path))?,
                    )?;
                }
                guard.check_accepted(current)?;
            }
            let bytes = std::fs::read(payload.join(&file.path))?;
            ensure!(
                bytes.len() as u64 == file.size && vz_core::pipeline::sha256(&bytes) == file.sha256,
                "reviewed payload changed before S3 write"
            );
            // Resume only byte-identical immutable objects after a partial upload.
            // A manifest 412 also requires byte-identical readback, since a
            // forbidden preflight cannot establish whether it already exists.
            if file.path == "manifest.json" {
                intent = Some(guard.intent(current, &format!("{endpoint}/{bucket}/{prefix}"))?);
                promotion_attempted = true;
            }
            let response = s3.request(Method::PUT, &file.path, &bytes)?;
            if response.status() != reqwest::StatusCode::PRECONDITION_FAILED {
                ensure!(
                    response.status().is_success(),
                    "S3 conditional write failed: HTTP {}",
                    response.status()
                );
            }
            guard.check_accepted(current)?;
            s3.readback(&file.path, &bytes)?;
        }
        // No remote deletion on an unknown PUT/promotion result. The durable intent
        // retains the exact destination; reconciliation must inspect those bytes.
        guard.check_accepted(current)?;
        guard.completed(&intent.context("missing S3 intent")?, &files)?;
        guard.resolve_verified_transfers(current, &format!("{endpoint}/{bucket}/{prefix}"), &files)
    })();
    result.map_err(|error| {
        if promotion_attempted {
            crate::review_transfer::uncertain(&format!("{endpoint}/{bucket}/{prefix}"), error)
        } else {
            error
        }
    })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct BucketList {
    prefix: String,
    is_truncated: bool,
    #[serde(default)]
    contents: Vec<BucketEntry>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct BucketEntry {
    key: String,
    #[serde(rename = "ETag")]
    etag: String,
    size: u64,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn upload_estate(
    guard: &crate::review_store::PackReview<'_>,
    current: &CurrentReview,
    artifact: &Path,
    expected: &crate::review::StagedArtifact,
    endpoint: &str,
    bucket: &str,
    region: &str,
    scope: Option<&str>,
) -> Result<serde_json::Value> {
    let origin = url::Url::parse(endpoint)?;
    ensure!(
        matches!(origin.scheme(), "http" | "https")
            && origin.username().is_empty()
            && origin.password().is_none()
            && origin.query().is_none()
            && origin.fragment().is_none()
            && origin.path() == "/",
        "Bucket endpoint must be an HTTP(S) origin"
    );
    ensure!(
        origin.scheme() == "https"
            || matches!(origin.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        "Bucket credentials require HTTPS outside loopback"
    );
    ensure!(
        !bucket.is_empty()
            && bucket.len() <= 255
            && !matches!(bucket, "." | "..")
            && bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
            && !region.is_empty()
            && region.len() <= 80
            && region
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "Invalid bucket or region"
    );
    let prefix = format!("vz/{}", current.pack_id);
    let endpoint = origin.as_str().trim_end_matches('/');
    ensure!(
        scope.is_none_or(|scope| scope == format!("bucket:{endpoint}/{bucket}")),
        "Destination differs from the recorded disclosure scope"
    );
    let s3 = S3 {
        client: Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(20))
            .timeout(std::time::Duration::from_secs(
                120 + expected.size.div_ceil(1024 * 1024),
            ))
            .build()?,
        endpoint,
        bucket,
        region,
        prefix,
        access: std::env::var("AWS_ACCESS_KEY_ID").context("AWS_ACCESS_KEY_ID required")?,
        secret: std::env::var("AWS_SECRET_ACCESS_KEY").context("AWS_SECRET_ACCESS_KEY required")?,
        session: std::env::var("AWS_SESSION_TOKEN").ok(),
        cancel: guard.cancellation_token(),
    };
    transfer_estate(guard, current, artifact, expected, &s3)
}

fn transfer_estate(
    guard: &crate::review_store::PackReview<'_>,
    current: &CurrentReview,
    artifact: &Path,
    expected: &crate::review::StagedArtifact,
    s3: &S3<'_>,
) -> Result<serde_json::Value> {
    use crate::{
        estate_pack::ZIP_NAME,
        review_store::{EstateDestinationCollision, EstateTransferState},
        review_transfer::uncertain,
    };
    use reqwest::StatusCode;

    const OWNER_HEADER: &str = "x-amz-meta-vz-transfer-id";
    let key = format!("{}/{ZIP_NAME}", s3.prefix);
    let destination = format!("bucket:{}/{}/{key}", s3.endpoint, s3.bucket);
    let (intent, state) = guard.estate_intent(current, &destination, || {
        ensure!(
            s3.estate_prefix()?.is_empty(),
            "Estate bucket prefix already contains objects"
        );
        Ok(())
    })?;
    // The local intent is durable before sending its random ID with the PUT.
    // A retry can recover a lost response only from an object bearing that ID.
    let transfer_id = intent.job_id.to_string();
    let is_owned = |response: &Response| {
        response
            .headers()
            .get(OWNER_HEADER)
            .and_then(|v| v.to_str().ok())
            == Some(transfer_id.as_str())
    };
    let result = (|| {
        guard.check_accepted(current)?;
        let previous = if state == EstateTransferState::Fresh {
            None
        } else {
            Some(s3.request(Method::HEAD, ZIP_NAME, &[])?)
        };
        let metadata = if let Some(response) = previous.filter(|response| {
            !matches!(
                response.status(),
                StatusCode::NOT_FOUND | StatusCode::FORBIDDEN
            )
        }) {
            response
        } else {
            ensure!(
                state != EstateTransferState::Complete,
                "Previously verified bucket object is unavailable"
            );
            let listed = s3.estate_prefix()?;
            if listed.is_empty() {
                let hash = String::from(expected.sha256.clone());
                crate::review_transfer::estate_readback(artifact, expected, &|| {
                    guard.check_policy()
                })?;
                guard.check_accepted(current)?;
                let response = s3.request_bound(
                    Method::PUT,
                    Some(ZIP_NAME),
                    &hash,
                    Some((Box::new(std::fs::File::open(artifact)?), expected.size)),
                    BTreeMap::from([
                        ("x-amz-meta-sha256", hash.clone()),
                        (OWNER_HEADER, transfer_id.clone()),
                    ]),
                )?;
                if response.status() == StatusCode::PRECONDITION_FAILED
                    && state == EstateTransferState::Fresh
                {
                    guard.estate_reject_collision(&intent)?;
                }
                // An earlier pending PUT can become visible between HEAD and PUT.
                ensure!(
                    response.status().is_success()
                        || response.status() == StatusCode::PRECONDITION_FAILED,
                    "Bucket conditional create failed: HTTP {}",
                    response.status()
                );
            } else {
                if state == EstateTransferState::Fresh {
                    guard.estate_reject_collision(&intent)?;
                }
                // A pending PUT can become visible between HEAD and LIST. LIST
                // omits the transfer ID, so verify ownership with a new HEAD.
                ensure!(
                    listed.iter().any(|entry| entry.key == key),
                    "Estate bucket prefix contains objects but the expected ZIP is unavailable"
                );
            }
            s3.request(Method::HEAD, ZIP_NAME, &[])?
        };
        ensure!(
            metadata.status().is_success(),
            "Bucket HEAD failed: HTTP {}",
            metadata.status()
        );
        if state != EstateTransferState::Complete && !is_owned(&metadata) {
            guard.estate_reject_collision(&intent)?;
        }
        ensure!(
            is_owned(&metadata),
            "Bucket object ownership could not be verified"
        );
        let hash = String::from(expected.sha256.clone());
        let header = |name| -> Result<_> {
            Ok(metadata
                .headers()
                .get(name)
                .context("Bucket verification header missing")?
                .to_str()?)
        };
        let etag = header("etag")?;
        let version = metadata
            .headers()
            .get("x-amz-version-id")
            .map(|v| v.to_str())
            .transpose()?;
        ensure!(
            !etag.is_empty()
                && header("x-amz-meta-sha256")? == hash
                && header("content-length")?.parse::<u64>()? == expected.size,
            "Bucket metadata differs from the accepted ZIP"
        );
        guard.check_accepted(current)?;
        let body = s3.request_bound(
            Method::GET,
            Some(ZIP_NAME),
            &vz_core::pipeline::sha256(&[]),
            None,
            BTreeMap::from([("if-match", etag.to_owned())]),
        )?;
        ensure!(
            body.status().is_success()
                && is_owned(&body)
                && body.headers().get("etag").and_then(|v| v.to_str().ok()) == Some(etag)
                && body
                    .headers()
                    .get("x-amz-version-id")
                    .map(|v| v.to_str())
                    .transpose()?
                    == version
                && body
                    .headers()
                    .get("x-amz-meta-sha256")
                    .and_then(|v| v.to_str().ok())
                    == Some(hash.as_str()),
            "Conditional bucket readback could not verify the committed ZIP"
        );
        let (size, readback_hash) =
            crate::hash_reader(body.take(expected.size + 1), &|| guard.check_policy())?;
        ensure!(
            size == expected.size && readback_hash == hash,
            "Bucket readback SHA-256 differs from the accepted ZIP"
        );
        let listed = s3.estate_prefix()?;
        ensure!(
            listed.len() == 1
                && listed[0].key == key
                && listed[0].etag == etag
                && listed[0].size == size,
            "Estate bucket prefix does not contain exactly the verified ZIP"
        );
        let selection = crate::handoff::bucket_selection_digest(
            &current.pack_id.to_string(),
            &[(key.as_str(), etag, size)],
        )?;
        let receipt = serde_json::json!({
            "destination": destination, "pack_id": current.pack_id, "key": key,
            "etag": etag, "version_id": version, "size": size, "sha256": hash,
            "selection_sha256": selection,
        });
        guard.estate_completed(&intent, &receipt)?;
        Ok(receipt)
    })();
    result.map_err(|error| {
        if error.is::<EstateDestinationCollision>() {
            error
        } else {
            uncertain(&destination, error)
        }
    })
}

/// Preseed the loopback bucket fixture, run its collision assertions, then clear the object.
#[cfg(feature = "test-support")]
pub fn with_preseeded_bucket_fixture(key: &str, hash: &str, bytes: Vec<u8>, check: impl FnOnce()) {
    let client = Client::new();
    let request = |request: reqwest::blocking::RequestBuilder| {
        request.send().unwrap().error_for_status().unwrap();
    };
    let put = client.put(key).header("x-amz-meta-sha256", hash);
    request(put.body(bytes));
    check();
    request(client.delete(key));
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use crate::{
        estate_pack::ZIP_NAME,
        listing_policy::ListingPolicy,
        review_store::{
            with_accepted_transfer_fixture, CurrentReview, EstateDestinationCollision, ReviewStore,
        },
    };
    use std::{
        fs,
        io::{BufRead, BufReader, Cursor, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
        time::Duration,
    };

    #[derive(Clone, Copy)]
    enum BucketWrite {
        Immediate,
        External,
        PendingPut,
        ForeignZipAfterPendingPut,
    }
    use BucketWrite::{External, ForeignZipAfterPendingPut, Immediate, PendingPut};

    fn serve_bucket(
        listener: TcpListener,
        stop: mpsc::Receiver<()>,
        prefix: &str,
        bytes: &[u8],
        write: BucketWrite,
    ) -> Vec<String> {
        let mut requests = Vec::new();
        let mut owner = None;
        let mut occupied = false;
        let mut pending_put = None;
        let hash = vz_core::pipeline::sha256(bytes);
        while stop.try_recv() == Err(mpsc::TryRecvError::Empty) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("Fixture listener: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut request = line.split_whitespace();
            let method = request.next().unwrap();
            let path = request.next().unwrap();
            let operation = if path.starts_with("/fixture?") {
                "LIST"
            } else {
                method
            };
            requests.push(operation.to_owned());
            let mut headers = BTreeMap::new();
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
            }
            let mut list_body = String::new();
            let mut metadata = String::new();
            let mut body = &[][..];
            let status = match operation {
                "LIST" => {
                    let contents = if occupied {
                        format!("<Contents><Key>{prefix}{ZIP_NAME}</Key><ETag>\"fixture\"</ETag><Size>{}</Size></Contents>", bytes.len())
                    } else {
                        String::new()
                    };
                    list_body = format!("<ListBucketResult><Prefix>{prefix}</Prefix><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>");
                    occupied |= matches!(write, External);
                    "200 OK"
                }
                "PUT" if occupied => "412 Precondition Failed",
                "PUT" => {
                    assert_eq!(headers["if-none-match"], "*");
                    assert_eq!(headers["x-amz-meta-sha256"], hash);
                    let mut uploaded = vec![0; bytes.len()];
                    reader.read_exact(&mut uploaded).unwrap();
                    assert_eq!(uploaded, bytes);
                    owner = headers.remove("x-amz-meta-vz-transfer-id");
                    if matches!(write, PendingPut | ForeignZipAfterPendingPut) {
                        // Keep the connection open without replying so the client times out.
                        pending_put = Some(stream);
                        continue;
                    }
                    occupied = true;
                    "200 OK"
                }
                "HEAD" | "GET" if occupied => {
                    metadata = format!("ETag: \"fixture\"\r\nx-amz-meta-sha256: {hash}\r\n");
                    if let Some(owner) = &owner {
                        metadata.push_str(&format!("x-amz-meta-vz-transfer-id: {owner}\r\n"));
                    }
                    if operation == "GET" {
                        assert_eq!(headers["if-match"], "\"fixture\"");
                        body = bytes;
                    }
                    "200 OK"
                }
                "HEAD" | "GET" => "404 Not Found",
                _ => panic!("Unexpected fixture request: {operation} {path}"),
            };
            if operation == "LIST" {
                body = list_body.as_bytes();
            }
            let len = if operation == "HEAD" && occupied {
                bytes.len()
            } else {
                body.len()
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {len}\r\n{metadata}\r\n"
            )
            .unwrap();
            stream.write_all(body).unwrap();
            if operation == "HEAD" && !occupied && pending_put.take().is_some() {
                // The retry just received a miss. Its next LIST will see the ZIP.
                occupied = true;
                if matches!(write, ForeignZipAfterPendingPut) {
                    owner = Some("foreign".into());
                }
            }
        }
        requests
    }

    fn with_bucket(
        lease_offset: u16,
        write: BucketWrite,
        run: impl FnOnce(&ReviewStore, &ListingPolicy, &CurrentReview, &Path, &S3<'_>),
    ) -> Vec<String> {
        let port = std::env::var("KD_BRIDGE_PORT_BASE")
            .map(|value| {
                let count = std::env::var("KD_BRIDGE_PORT_COUNT")
                    .unwrap()
                    .parse::<u16>()
                    .unwrap();
                assert!(lease_offset < count);
                value.parse::<u16>().unwrap() + lease_offset
            })
            .unwrap_or(0);
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("fixture.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"matching ZIP contents").unwrap();
        let bytes = zip.finish().unwrap().into_inner();
        let mut requests = Vec::new();
        with_accepted_transfer_fixture(ZIP_NAME, &bytes, |store, policy, current, directory| {
            let s3 = S3 {
                client: Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_secs(5))
                    .build()
                    .unwrap(),
                endpoint: &endpoint,
                bucket: "fixture",
                region: "us-east-1",
                prefix: format!("vz/{}", current.pack_id),
                access: "fixture".into(),
                secret: "fixture".into(),
                session: None,
                cancel: tokio_util::sync::CancellationToken::new(),
            };
            let prefix = format!("{}/", s3.prefix);
            let bytes = &bytes;
            thread::scope(|scope| {
                let (stop, running) = mpsc::channel();
                let server =
                    scope.spawn(move || serve_bucket(listener, running, &prefix, bytes, write));
                run(store, policy, current, directory, &s3);
                drop(stop);
                requests = server.join().unwrap();
            });
        });
        requests
    }

    fn attempt(
        store: &ReviewStore,
        policy: &ListingPolicy,
        current: &CurrentReview,
        directory: &Path,
        s3: &S3<'_>,
    ) -> Result<serde_json::Value> {
        let guard = store.lock(policy, current.pack_id)?;
        let artifact = directory.join("payload").join(ZIP_NAME);
        let expected =
            crate::estate_pack::artifact(fs::File::open(&artifact)?, ZIP_NAME, &|| Ok(()))?;
        transfer_estate(&guard, current, &artifact, &expected, s3)
    }

    #[test]
    fn estate_bucket_second_listing_collision_is_durable() {
        let requests = with_bucket(0, External, |store, policy, current, directory, s3| {
            for _ in 0..2 {
                let error = attempt(store, policy, current, directory, s3).unwrap_err();
                assert!(error.is::<EstateDestinationCollision>(), "{error:#}");
            }
            let names: Vec<_> = fs::read_dir(directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(names
                .iter()
                .any(|name| name.starts_with("estate-collision-")));
            assert!(!names
                .iter()
                .any(|name| name.starts_with("estate-receipt-") || name.starts_with("completed-")));
        });
        assert_eq!(requests, ["LIST", "LIST"]);
    }

    #[test]
    fn estate_bucket_pending_intent_cannot_claim_an_unowned_zip() {
        let requests = with_bucket(2, External, |store, policy, current, directory, s3| {
            let guard = store.lock(policy, current.pack_id).unwrap();
            let destination = format!(
                "bucket:{}/{}/{}/{ZIP_NAME}",
                s3.endpoint, s3.bucket, s3.prefix
            );
            assert!(s3.estate_prefix().unwrap().is_empty());
            let (intent, _) = guard
                .estate_intent(current, &destination, || Ok(()))
                .unwrap();
            drop(guard);
            let error = attempt(store, policy, current, directory, s3).unwrap_err();
            assert!(error.is::<EstateDestinationCollision>(), "{error:#}");
            for record in ["estate-receipt", "completed"] {
                assert!(!directory
                    .join(format!("{record}-{}.json", intent.job_id))
                    .exists());
            }
        });
        assert_eq!(requests, ["LIST", "HEAD"]);
    }

    #[test]
    fn estate_bucket_recovers_lost_receipt_for_its_own_put() {
        let requests = with_bucket(1, Immediate, |store, policy, current, directory, s3| {
            let receipt = attempt(store, policy, current, directory, s3).unwrap();
            for entry in fs::read_dir(directory).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("estate-receipt-") || name.starts_with("completed-") {
                    fs::remove_file(entry.path()).unwrap();
                }
            }
            assert_eq!(
                attempt(store, policy, current, directory, s3).unwrap(),
                receipt
            );
        });
        assert_eq!(
            requests,
            ["LIST", "LIST", "PUT", "HEAD", "GET", "LIST", "HEAD", "GET", "LIST"]
        );
    }

    fn assert_put_times_out(
        store: &ReviewStore,
        policy: &ListingPolicy,
        current: &CurrentReview,
        directory: &Path,
        s3: &S3<'_>,
    ) {
        let short_timeout = S3 {
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(1))
                .build()
                .unwrap(),
            ..s3.clone()
        };
        let error = attempt(store, policy, current, directory, &short_timeout).unwrap_err();
        assert!(
            error.chain().any(|cause| cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)),
            "{error:#}"
        );
    }

    #[test]
    fn estate_bucket_recovers_put_that_becomes_visible_after_retry_head() {
        let requests = with_bucket(3, PendingPut, |store, policy, current, directory, s3| {
            assert_put_times_out(store, policy, current, directory, s3);
            let receipt = attempt(store, policy, current, directory, s3).unwrap();
            assert_eq!(receipt["key"], format!("{}/{ZIP_NAME}", s3.prefix));
            assert_eq!(
                attempt(store, policy, current, directory, s3).unwrap(),
                receipt
            );
        });
        assert_eq!(
            requests,
            ["LIST", "LIST", "PUT", "HEAD", "LIST", "HEAD", "GET", "LIST", "HEAD", "GET", "LIST"]
        );
    }

    #[test]
    fn estate_bucket_rejects_foreign_zip_that_becomes_visible_after_retry_head() {
        let requests = with_bucket(
            4,
            ForeignZipAfterPendingPut,
            |store, policy, current, directory, s3| {
                assert_put_times_out(store, policy, current, directory, s3);
                for _ in 0..2 {
                    let error = attempt(store, policy, current, directory, s3).unwrap_err();
                    assert!(error.is::<EstateDestinationCollision>(), "{error:#}");
                }
                assert!(!fs::read_dir(directory).unwrap().any(|entry| {
                    let name = entry.unwrap().file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("estate-receipt-") || name.starts_with("completed-")
                }));
            },
        );
        assert_eq!(requests, ["LIST", "LIST", "PUT", "HEAD", "LIST", "HEAD"]);
    }
}

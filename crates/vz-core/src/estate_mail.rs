//! Bounded MBOX framing and inert MIME projection for the estate worker.
use crate::estate_inventory::{document_projection, Extraction, Kind, Status};
use crate::pipeline::sha256;
use anyhow::{bail, ensure, Context, Result};
use mailparse::{DispositionType, MailHeaderMap};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, io::BufRead, path::Path};

// The 128 MiB message and 256 MiB projection limits leave ample headroom
// for MIME decoding below the worker's 1,536 MiB RSS watchdog.
pub const MAX_MESSAGE_BYTES: usize = 128 * 1024 * 1024;
const MAX_DEPTH: usize = 16;
const MAX_PARTS: usize = 512;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_ENVELOPE_BYTES: usize = 1024;
const MAX_PROJECTED_BYTES: usize = 2 * MAX_MESSAGE_BYTES;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct MessageSpan {
    pub offset: u64,
    pub length: u64,
}

pub(crate) struct FramedMessage {
    pub span: MessageSpan,
    pub bytes: Option<Vec<u8>>,
}

/// Only a line-start Unix envelope with a recognized ctime date, following
/// the archive start or an empty line, can delimit mail. Quoted From lines
/// stay inside the message. An oversized line is consumed in bounded chunks.
pub(crate) fn stream_mbox(
    mut input: impl BufRead,
    check: &dyn Fn() -> Result<()>,
    mut emit: impl FnMut(FramedMessage) -> Result<()>,
) -> Result<()> {
    let mut offset = 0u64;
    let mut start = None;
    let mut previous_empty = true;
    let mut in_headers = false;
    let mut message = Some(Vec::new());
    let mut prefix = Vec::with_capacity(MAX_ENVELOPE_BYTES);
    check()?;
    let mut next_check = 1024 * 1024;
    loop {
        let line = offset;
        prefix.clear();
        let mut long = false;
        loop {
            let buffer = input.fill_buf()?;
            if buffer.is_empty() {
                break;
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let count = newline.map_or(buffer.len(), |index| index + 1);
            let piece = &buffer[..count];
            if long {
                append(&mut message, piece);
            } else if prefix.len() + count > MAX_ENVELOPE_BYTES {
                ensure!(start.is_some(), "MBOX envelope could not be established");
                long = true;
                append(&mut message, &prefix);
                append(&mut message, piece);
            } else {
                prefix.extend_from_slice(piece);
            }
            input.consume(count);
            offset += count as u64;
            if offset >= next_check {
                check()?;
                next_check = offset + 1024 * 1024;
            }
            if newline.is_some() {
                break;
            }
        }
        if offset == line {
            if let Some(start) = start {
                emit(FramedMessage {
                    span: MessageSpan {
                        offset: start,
                        length: offset - start,
                    },
                    bytes: message,
                })?;
            }
            return Ok(());
        }
        let separator = !long && prefix.ends_with(b"\n") && envelope(&prefix);
        if separator && previous_empty {
            if let Some(start) = start {
                emit(FramedMessage {
                    span: MessageSpan {
                        offset: start,
                        length: line - start,
                    },
                    bytes: message.take(),
                })?;
            }
            start = Some(offset);
            message = Some(Vec::new());
            previous_empty = false;
            in_headers = true;
        } else {
            ensure!(start.is_some(), "MBOX envelope could not be established");
            ensure!(!separator, "MBOX message separator could not be verified");
            if !long {
                if in_headers
                    && prefix
                        .get(..15)
                        .is_some_and(|field| field.eq_ignore_ascii_case(b"content-length:"))
                {
                    bail!("MBOX Content-Length dialect is unsupported");
                }
                append(&mut message, &prefix);
            }
            previous_empty = !long && matches!(prefix.as_slice(), b"\n" | b"\r\n");
            if previous_empty {
                in_headers = false;
            }
        }
    }
}

fn append(message: &mut Option<Vec<u8>>, bytes: &[u8]) {
    if let Some(buffer) = message {
        let needed = buffer.len() + bytes.len();
        if needed > MAX_MESSAGE_BYTES {
            *message = None;
            return;
        }
        if needed > buffer.capacity() {
            let capacity = needed.max(buffer.capacity() * 2).min(MAX_MESSAGE_BYTES);
            buffer.reserve_exact(capacity - buffer.len());
        }
        buffer.extend_from_slice(bytes);
    }
}

fn envelope(line: &[u8]) -> bool {
    let Ok(line) = std::str::from_utf8(line) else {
        return false;
    };
    let mut fields = line.split_ascii_whitespace();
    if fields.next() != Some("From") || fields.next().is_none() {
        return false;
    }
    let Some(weekday) = fields.next() else {
        return false;
    };
    let Some(month) = fields.next() else {
        return false;
    };
    let Some(day) = fields.next().and_then(|v| v.parse::<u8>().ok()) else {
        return false;
    };
    let Some(time) = fields.next() else {
        return false;
    };
    let Some(year_or_zone) = fields.next() else {
        return false;
    };
    let year = if year_or_zone.len() == 4 && year_or_zone.bytes().all(|b| b.is_ascii_digit()) {
        year_or_zone
    } else {
        let Some(year) = fields.next() else {
            return false;
        };
        if !zone(year_or_zone) {
            return false;
        }
        year
    };
    let suffix_ok = fields.next().is_none_or(|suffix| {
        if suffix == "remote" {
            fields.next() == Some("from") && fields.next().is_some() && fields.next().is_none()
        } else {
            zone(suffix) && fields.next().is_none()
        }
    });
    let time = time.as_bytes();
    line.starts_with("From ")
        && ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"].contains(&weekday)
        && [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ]
        .contains(&month)
        && (1..=31).contains(&day)
        && time.len() == 8
        && time[2] == b':'
        && time[5] == b':'
        && [&time[..2], &time[3..5], &time[6..]]
            .into_iter()
            .zip([23, 59, 60])
            .all(|(value, max)| {
                value.iter().all(u8::is_ascii_digit)
                    && (value[0] - b'0') * 10 + value[1] - b'0' <= max
            })
        && year.len() == 4
        && year.bytes().all(|b| b.is_ascii_digit())
        && suffix_ok
}

fn zone(value: &str) -> bool {
    (2..=5).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_uppercase())
        || value.len() == 5
            && matches!(value.as_bytes()[0], b'+' | b'-')
            && value.as_bytes()[1..].iter().all(u8::is_ascii_digit)
}

pub(crate) fn unescape_mbox(input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    for line in input.split_inclusive(|byte| *byte == b'\n') {
        let quoted = line.iter().take_while(|byte| **byte == b'>').count();
        let unescape = quoted > 0 && line[quoted..].starts_with(b"From ");
        output.extend_from_slice(&line[usize::from(unescape)..]);
    }
    output
}

#[derive(Debug, Deserialize, Serialize)]
pub struct MailItem {
    /// MIME entity path, across multipart and encapsulated message boundaries.
    pub part: Vec<u16>,
    pub parent: Option<usize>,
    pub kind: Kind,
    pub format: String,
    pub size: Option<u64>,
    pub content_date: Option<i64>,
    pub extraction: Extraction,
}

pub(crate) fn project(input: &[u8], pdfium: Option<&Path>) -> Vec<MailItem> {
    let mut parser = Mime {
        items: Vec::new(),
        parts: 0,
        budget: MAX_PROJECTED_BYTES,
        pdfium,
        digest: None,
    };
    parser.message(input, vec![], None, 1);
    parser.items
}

pub(crate) fn decoded_digest(input: &[u8], part: &[u16], kind: Kind) -> Result<(u64, String)> {
    let mut parser = Mime {
        items: Vec::new(),
        parts: 0,
        budget: MAX_PROJECTED_BYTES,
        pdfium: None,
        digest: Some(DigestTarget {
            part,
            kind,
            result: None,
        }),
    };
    parser.message(input, vec![], None, 1);
    parser
        .digest
        .and_then(|target| target.result)
        .context("Inventory MIME part could not be verified")
}

struct DigestTarget<'a> {
    part: &'a [u16],
    kind: Kind,
    result: Option<(u64, String)>,
}

struct Mime<'a> {
    items: Vec<MailItem>,
    parts: usize,
    budget: usize,
    pdfium: Option<&'a Path>,
    digest: Option<DigestTarget<'a>>,
}

#[derive(Default)]
struct Body {
    plain: Option<Result<String>>,
    html: Option<Result<String>>,
}

impl Mime<'_> {
    fn record_digest(&mut self, part: &[u16], kind: Kind, bytes: &[u8]) {
        if let Some(target) = self
            .digest
            .as_mut()
            .filter(|target| target.part == part && target.kind == kind)
        {
            target.result = Some((bytes.len() as u64, sha256(bytes)));
        }
    }

    fn message(&mut self, input: &[u8], part: Vec<u16>, parent: Option<usize>, depth: usize) {
        self.record_digest(&part, Kind::Message, input);
        let index = self.items.len();
        self.items.push(MailItem {
            part: part.clone(),
            parent,
            kind: Kind::Message,
            format: "eml".into(),
            size: Some(input.len() as u64),
            content_date: None,
            extraction: Extraction::default(),
        });
        let result = (|| -> Result<Extraction> {
            let (headers, content) = headers(input).inspect_err(|_| self.parts += 1)?;
            let mut projected = Extraction::default();
            if self.digest.is_none() {
                for name in ["From", "To", "Cc", "Bcc", "Date", "Subject"] {
                    for (index, header) in headers.get_all_headers(name).into_iter().enumerate() {
                        let value = header.get_value_utf8()?;
                        projected.add(format!("mail/header/{name}/{}", index + 1), value);
                    }
                }
                self.items[index].content_date = headers
                    .get_first_value("Date")
                    .as_deref()
                    .and_then(rfc_date);
            }
            let mut body = Body::default();
            let result = self.entity(
                &headers, content, &part, index, depth, true, false, false, &mut body,
            );
            let body_result = body.plain.or(body.html).transpose();
            if let Err(error) = result.as_ref().and(body_result.as_ref()) {
                projected.status = classify(error);
            }
            if let Ok(Some(body)) = body_result {
                projected.add("mail/body".into(), body);
            }
            Ok(projected)
        })();
        let extraction = result.unwrap_or_else(|error| Extraction::with_status(classify(&error)));
        self.items[index].extraction = self.bounded(extraction);
    }

    #[allow(clippy::too_many_arguments)]
    fn entity(
        &mut self,
        fields: &[mailparse::MailHeader<'_>],
        content: &[u8],
        part: &[u16],
        parent: usize,
        depth: usize,
        root: bool,
        digest: bool,
        inline_file: bool,
        body: &mut Body,
    ) -> Result<()> {
        ensure!(
            depth <= MAX_DEPTH && self.parts < MAX_PARTS,
            "MIME resource limit"
        );
        self.parts += 1;
        let content_type = single(fields, "Content-Type")?;
        let mime = mailparse::parse_content_type(content_type.as_deref().unwrap_or(if digest {
            "message/rfc822"
        } else {
            "text/plain"
        }));
        ensure!(
            mime.mimetype
                .split_once('/')
                .is_some_and(|(family, subtype)| {
                    !family.is_empty()
                        && !subtype.is_empty()
                        && family.bytes().chain(subtype.bytes()).all(|b| {
                            b.is_ascii_alphanumeric()
                                || matches!(b, b'+' | b'-' | b'.' | b'_' | b'!')
                        })
                }),
            "invalid MIME media type"
        );
        let disposition = single(fields, "Content-Disposition")?
            .map(|value| mailparse::parse_content_disposition(&value));
        let transfer = single(fields, "Content-Transfer-Encoding")?.unwrap_or_default();
        let filename = disposition
            .as_ref()
            .and_then(|d| d.params.get("filename"))
            .or_else(|| mime.params.get("name"));
        if mime.mimetype.starts_with("multipart/")
            && filename.is_none()
            && !inline_file
            && !disposition
                .as_ref()
                .is_some_and(|d| d.disposition == DispositionType::Attachment)
        {
            ensure!(
                matches!(
                    transfer.to_ascii_lowercase().as_str(),
                    "" | "7bit" | "8bit" | "binary"
                ),
                "invalid multipart encoding"
            );
            let boundary = mime
                .params
                .get("boundary")
                .context("missing multipart boundary")?;
            ensure!(
                !boundary.is_empty()
                    && boundary.len() <= 70
                    && boundary.bytes().all(|b| b.is_ascii_graphic() || b == b' '),
                "invalid multipart boundary"
            );
            // A related MIME group has one root body and inline resources;
            // force non-root text parts to be inventoried as files as well.
            let related = mime.mimetype == "multipart/related";
            let related_start = mime.params.get("start");
            let mut matched_root = false;
            return multipart(content, boundary.as_bytes(), |child, ordinal| {
                ensure!(
                    depth < MAX_DEPTH && self.parts < MAX_PARTS,
                    "MIME resource limit"
                );
                let mut at = part.to_vec();
                at.push(ordinal);
                let (headers, content) = headers(child).inspect_err(|error| {
                    self.parts += 1;
                    self.skipped(&at, parent, error);
                })?;
                let related_body = !related
                    || related_start.map_or(ordinal == 1, |start| {
                        headers.get_first_value("Content-ID").as_ref() == Some(start)
                    });
                ensure!(
                    !related || !related_body || !matched_root,
                    "duplicate related body"
                );
                matched_root |= related_body;
                self.entity(
                    &headers,
                    content,
                    &at,
                    parent,
                    depth + 1,
                    related && related_body,
                    mime.mimetype == "multipart/digest",
                    !related_body,
                    body,
                )
                .inspect_err(|error| self.skipped(&at, parent, error))
            })
            .and_then(|()| {
                ensure!(
                    !related || matched_root,
                    "related body could not be identified"
                );
                Ok(())
            });
        }
        let body_type = matches!(mime.mimetype.as_str(), "text/plain" | "text/html");
        let body_part = body_type
            && !inline_file
            && filename.is_none()
            && !disposition
                .as_ref()
                .is_some_and(|value| value.disposition == DispositionType::Attachment)
            && (root || fields.get_first_header("Content-ID").is_none());
        if body_part {
            if self.digest.is_some() {
                return Ok(());
            }
            let target = if mime.mimetype == "text/plain" {
                &mut body.plain
            } else {
                &mut body.html
            };
            if target.is_none() {
                *target = Some((|| {
                    let bytes = decode_transfer(content, &transfer)?;
                    let text = decode_text(&bytes, mime.params.get("charset").map(String::as_str))?;
                    let text = if mime.mimetype == "text/html" {
                        let projection =
                            crate::office::projection::extract_estate_html_text(&text)?;
                        html_body(projection)
                    } else {
                        text.into_owned()
                    };
                    Ok(normalize(&text))
                })());
            }
        } else {
            self.attachment(
                content,
                part,
                parent,
                depth,
                &transfer,
                &mime,
                filename.map(String::as_str),
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn attachment(
        &mut self,
        content: &[u8],
        part: &[u16],
        parent: usize,
        depth: usize,
        transfer: &str,
        mime: &mailparse::ParsedContentType,
        filename: Option<&str>,
    ) {
        let format = attachment_format(&mime.mimetype, filename);
        let decoded = decode_transfer(content, transfer);
        if let Ok(bytes) = &decoded {
            self.record_digest(part, Kind::Attachment, bytes);
        }
        let size = decoded.as_ref().ok().map(|bytes| bytes.len() as u64);
        let index = self.items.len();
        let nested = format == "eml";
        let archive = format == "mbox";
        let extraction = match &decoded {
            Err(error) => Extraction::with_status(classify(error)),
            Ok(_) if (nested || archive) && (depth >= MAX_DEPTH || self.parts >= MAX_PARTS) => {
                Extraction::with_status(Status::Limit)
            }
            Ok(_) if nested || archive => Extraction::with_status(Status::Container),
            Ok(_) if mime.mimetype.starts_with("multipart/") => {
                Extraction::with_status(Status::Unsupported)
            }
            Ok(_) if self.digest.is_some() => Extraction::default(),
            Ok(bytes) => self.bounded(document_projection(&format, bytes, self.pdfium)),
        };
        self.items.push(MailItem {
            part: part.to_vec(),
            parent: Some(parent),
            kind: Kind::Attachment,
            format,
            size,
            content_date: None,
            extraction,
        });
        if self.items[index].extraction.status == Status::Container {
            let bytes = decoded.expect("container has decoded bytes");
            if nested {
                let mut at = part.to_vec();
                at.push(0);
                self.message(&bytes, at, Some(index), depth + 1);
            } else if archive {
                let mut ordinal = 0u16;
                let result =
                    stream_mbox(std::io::Cursor::new(bytes.as_ref()), &|| Ok(()), |frame| {
                        ensure!(self.parts < MAX_PARTS, "MIME resource limit");
                        ordinal += 1;
                        let mut at = part.to_vec();
                        at.extend([0, ordinal]);
                        let raw = frame.bytes.context("MIME resource limit")?;
                        self.message(&unescape_mbox(&raw), at, Some(index), depth + 1);
                        Ok(())
                    });
                if let Err(error) = result {
                    self.items[index].extraction.status = classify(&error);
                }
            }
        }
    }

    fn skipped(&mut self, part: &[u16], parent: usize, error: &anyhow::Error) {
        self.items.push(MailItem {
            part: part.to_vec(),
            parent: Some(parent),
            kind: Kind::SkippedEntry,
            format: "unknown".into(),
            size: None,
            content_date: None,
            extraction: Extraction::with_status(classify(error)),
        });
    }

    fn bounded(&mut self, extraction: Extraction) -> Extraction {
        let bytes = extraction
            .units
            .iter()
            .map(|u| u.location.len() + u.value.len() + 32)
            .sum();
        match self.budget.checked_sub(bytes) {
            Some(remaining) => {
                self.budget = remaining;
                extraction
            }
            None => Extraction::with_status(Status::Limit),
        }
    }
}

fn headers(input: &[u8]) -> Result<(Vec<mailparse::MailHeader<'_>>, &[u8])> {
    let within_limit = &input[..input.len().min(MAX_HEADER_BYTES)];
    let mut end = 0;
    let mut saw_field = false;
    for line in within_limit.split_inclusive(|byte| *byte == b'\n') {
        end += line.len();
        if matches!(line, b"\n" | b"\r\n") {
            let (headers, body) = mailparse::parse_headers(&input[..end])?;
            ensure!(body == end, "invalid MIME header framing");
            return Ok((headers, &input[end..]));
        }
        let value = line.strip_suffix(b"\n").unwrap_or(line);
        let value = value.strip_suffix(b"\r").unwrap_or(value);
        ensure!(
            value
                .iter()
                .all(|byte| *byte >= b' ' && *byte != 127 || *byte == b'\t'),
            "invalid MIME header byte"
        );
        if matches!(value.first(), Some(b' ' | b'\t')) {
            ensure!(saw_field, "unexpected folded header");
        } else {
            let colon = value
                .iter()
                .position(|byte| *byte == b':')
                .context("invalid MIME header")?;
            ensure!(
                colon > 0 && value[..colon].iter().all(u8::is_ascii_graphic),
                "invalid MIME header name"
            );
            saw_field = true;
        }
    }
    ensure!(input.len() < MAX_HEADER_BYTES, "MIME resource limit");
    bail!("missing MIME header terminator")
}

fn single(headers: &[mailparse::MailHeader<'_>], name: &str) -> Result<Option<String>> {
    let mut values = headers.get_all_headers(name).into_iter();
    let value = values
        .next()
        .map(|value| value.get_value_utf8())
        .transpose()?;
    ensure!(values.next().is_none(), "duplicate MIME control header");
    Ok(value)
}

fn multipart(
    mut content: &[u8],
    boundary: &[u8],
    mut emit: impl FnMut(&[u8], u16) -> Result<()>,
) -> Result<()> {
    let mut start = None;
    let mut ordinal = 0u16;
    let mut failure = None;
    while !content.is_empty() {
        let length = content
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(content.len(), |i| i + 1);
        let line = &content[..length];
        let value = line.strip_suffix(b"\n").unwrap_or(line);
        let value = value.strip_suffix(b"\r").unwrap_or(value);
        let marker = value
            .strip_prefix(b"--")
            .and_then(|v| v.strip_prefix(boundary));
        if let Some(marker) = marker {
            let end = marker.starts_with(b"--");
            let rest = if end { &marker[2..] } else { marker };
            if rest.iter().all(|byte| matches!(byte, b' ' | b'\t')) {
                if let Some(previous) = start {
                    // The CRLF before a boundary belongs to its delimiter.
                    // Keep the blank header separator for an empty MIME body.
                    let bytes: &[u8] = previous;
                    let length = bytes.len() - content.len();
                    let child = &bytes[..length];
                    let trimmed = child
                        .strip_suffix(b"\r\n")
                        .or_else(|| child.strip_suffix(b"\n"))
                        .unwrap_or(child);
                    ordinal += 1;
                    if let Err(error) = emit(
                        if headers(trimmed).is_ok() {
                            trimmed
                        } else {
                            child
                        },
                        ordinal,
                    ) {
                        if classify(&error) == Status::Limit {
                            return Err(error);
                        }
                        failure.get_or_insert(error);
                    }
                }
                if end {
                    ensure!(ordinal > 0, "empty MIME multipart");
                    return failure.map_or(Ok(()), Err);
                }
                start = Some(&content[length..]);
            }
        }
        content = &content[length..];
    }
    bail!("unterminated MIME multipart")
}

fn decode_transfer<'a>(input: &'a [u8], transfer: &str) -> Result<Cow<'a, [u8]>> {
    Ok(match transfer.trim().to_ascii_lowercase().as_str() {
        "" | "7bit" | "8bit" | "binary" => Cow::Borrowed(input),
        "base64" => {
            let compact: Vec<_> = input
                .iter()
                .copied()
                .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                .collect();
            Cow::Owned(
                data_encoding::BASE64
                    .decode(&compact)
                    .context("invalid MIME base64")?,
            )
        }
        "quoted-printable" => Cow::Owned(
            quoted_printable::decode(input, quoted_printable::ParseMode::Strict)
                .context("invalid quoted-printable")?,
        ),
        _ => bail!("unsupported MIME transfer encoding"),
    })
}

fn decode_text<'a>(bytes: &'a [u8], charset: Option<&str>) -> Result<Cow<'a, str>> {
    let decoded = match charset {
        None => Cow::Borrowed(std::str::from_utf8(bytes)?),
        Some(label) if label.eq_ignore_ascii_case("us-ascii") => {
            ensure!(bytes.is_ascii(), "invalid ASCII MIME text");
            Cow::Borrowed(std::str::from_utf8(bytes)?)
        }
        Some(label) => encoding_rs::Encoding::for_label(label.as_bytes())
            .context("unsupported MIME character encoding")?
            .decode_without_bom_handling_and_without_replacement(bytes)
            .context("invalid MIME text encoding")?,
    };
    ensure!(!decoded.contains('\0'), "binary MIME body");
    Ok(decoded)
}

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn html_body(projection: crate::office::projection::Projection) -> String {
    let mut out = String::new();
    let mut previous = "";
    for node in &projection.nodes {
        let block = node.location.split('/').nth(1).unwrap_or_default();
        if !out.is_empty() && previous != block {
            out.push('\n');
        }
        out.push_str(&node.text);
        previous = block;
    }
    out
}

fn rfc_date(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|date| date.timestamp())
}

fn attachment_format(media: &str, filename: Option<&str>) -> String {
    if matches!(media, "message/rfc822" | "message/global") {
        return "eml".into();
    }
    if let Some(ext) = filename
        .and_then(|name| Path::new(name).extension())
        .and_then(|e| e.to_str())
    {
        return crate::estate_inventory::safe_extension(ext);
    }
    match media {
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/html" => "html",
        "text/csv" => "csv",
        "application/pdf" => "pdf",
        "application/mbox" => "mbox",
        "image/png" => "png",
        "image/jpeg" => "jpeg",
        "image/tiff" => "tiff",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        _ => return media.chars().take(80).collect(),
    }
    .into()
}

fn classify(error: &anyhow::Error) -> Status {
    let text = error.to_string();
    if text.contains("resource limit") || text.contains("_EXCEEDED") {
        Status::Limit
    } else if text.contains("VISIBILITY_UNPROVEN") || text.contains("VISIBILITY_UNKNOWN") {
        Status::VisibilityUnproven
    } else if text.contains("unsupported MIME") {
        Status::Unsupported
    } else {
        Status::Malformed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor, Read};

    #[test]
    fn estate_inventory_projects_large_message() {
        let mut message = b"Subject: large\r\n\r\n".to_vec();
        message.resize(17 * 1024 * 1024, b'x');
        let mut frame = (message.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(&message);
        let decoded = crate::worker::read_estate_message(frame.as_slice()).unwrap();
        let items = project(&decoded, None);
        assert_eq!(items[0].extraction.status, Status::Extracted);
        assert_eq!(items[0].size, Some(message.len() as u64));
        assert!(items[0]
            .extraction
            .units
            .iter()
            .any(|unit| { unit.location == "mail/body" && unit.value.len() > 16 * 1024 * 1024 }));
    }

    #[test]
    fn estate_mbox_recovers_after_an_oversized_message_without_buffering_long_lines() {
        let first =
            b"From a@example.test Sat Dec  5 10:00:00 2026\nSubject: first\n\n>From quoted\n\n";
        let second = b"From a@example.test Sat Dec  5 11:00:00 2026\nSubject: second\n\n";
        let third =
            b"\n\nFrom a@example.test Sat Dec  5 12:00:00 2026\nSubject: third\n\nLast body.\n";
        let archive = first
            .as_slice()
            .chain(second.as_slice())
            .chain(std::io::repeat(b'x').take(MAX_MESSAGE_BYTES as u64 + 100))
            .chain(third.as_slice());
        let mut spans = Vec::new();
        stream_mbox(
            BufReader::with_capacity(257, archive),
            &|| Ok(()),
            |frame| {
                spans.push((frame.span, frame.bytes));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(spans.len(), 3);
        assert!(spans[1].0.length > MAX_MESSAGE_BYTES as u64);
        assert!(spans[1].1.is_none());
        let first = unescape_mbox(spans[0].1.as_ref().unwrap());
        assert!(first.ends_with(b"\nFrom quoted\n\n"));
        assert!(spans[2].1.as_ref().unwrap().ends_with(b"Last body.\n"));
        assert!(stream_mbox(
            Cursor::new(b"Subject: not an archive\n\nBody"),
            &|| Ok(()),
            |_| Ok(())
        )
        .is_err());
    }

    #[test]
    fn estate_mime_selects_plain_body_and_keeps_nested_attachments_and_headers() {
        let data = b"From: =?utf-8?Q?Ren=C3=A9?= <a@example.test>\r\nTo: t@example.test\r\nCc: c@example.test\r\nBcc: b@example.test\r\nSubject: Outer\r\nReceived: private-transport-header\r\nContent-Type: multipart/mixed; boundary=outer\r\n\r\n--outer\r\nContent-Type: multipart/alternative; boundary=alt\r\n\r\n--alt\r\nContent-Type: text/html\r\n\r\n<p>html fallback</p>\r\n--alt\r\nContent-Type: text/plain\r\n\r\nplain body\r\n--alt--\r\n--outer\r\nContent-Type: message/rfc822\r\nContent-Disposition: attachment; filename=nested.eml\r\n\r\nSubject: Nested\r\nContent-Type: multipart/mixed; boundary=nested\r\n\r\n--nested\r\nContent-Type: text/plain\r\nContent-Disposition: inline; filename=inline.txt\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--nested--\r\n--outer--\r\n";
        let items = project(data, None);
        assert_eq!(items.len(), 4);
        assert_eq!(
            items.iter().map(|item| item.parent).collect::<Vec<_>>(),
            [None, Some(0), Some(1), Some(2)]
        );
        assert_eq!(items[3].size, Some(5));
        assert_eq!(items[3].extraction.units[0].value, "hello");
        assert_eq!(
            decoded_digest(data, &items[3].part, Kind::Attachment).unwrap(),
            (5, sha256(b"hello"))
        );
        assert_eq!(
            decoded_digest(data, &items[2].part, Kind::Message).unwrap(),
            decoded_digest(data, &items[1].part, Kind::Attachment).unwrap()
        );
        let outer = &items[0].extraction;
        assert_eq!(outer.status, Status::Extracted);
        assert!(outer.units.iter().any(|unit| unit.value.contains("René")));
        assert!(outer.units.iter().any(|unit| unit.value == "plain body"));
        assert!(outer
            .units
            .iter()
            .all(|unit| !unit.value.contains("fallback") && !unit.value.contains("transport")));
        let html = project(b"Content-Type: text/html; charset=UTF-8\n\n<p>The <b>body</b></p><span hidden>secret</span>", None);
        assert_eq!(html[0].extraction.units[0].value, "The body");
    }

    #[test]
    fn estate_mime_rejects_malformed_and_bounds_depth_parts_and_frames() {
        let malformed = project(
            b"Subject: bad\nContent-Type: multipart/mixed; boundary=x\n\n--x\n",
            None,
        );
        assert_eq!(malformed[0].extraction.status, Status::Malformed);
        let mut nested = Vec::new();
        for index in 0..MAX_DEPTH {
            nested.extend_from_slice(
                format!("Content-Type: multipart/mixed; boundary=b{index}\n\n--b{index}\n")
                    .as_bytes(),
            );
        }
        nested.extend_from_slice(b"\nbody\n");
        for index in (0..MAX_DEPTH).rev() {
            nested.extend_from_slice(format!("--b{index}--\n").as_bytes());
        }
        assert_eq!(project(&nested, None)[0].extraction.status, Status::Limit);
        let mut wide = b"Content-Type: multipart/mixed; boundary=parts\n\n".to_vec();
        for _ in 0..MAX_PARTS {
            wide.extend_from_slice(b"--parts\nContent-Type: application/octet-stream\n\nx\n");
        }
        wide.extend_from_slice(b"--parts--\n");
        let result = project(&wide, None);
        assert_eq!(result[0].extraction.status, Status::Limit);
        assert_eq!(result.len(), MAX_PARTS);
        let prefix = ((MAX_MESSAGE_BYTES + 1) as u32).to_le_bytes();
        assert!(crate::worker::read_estate_message(prefix.as_slice())
            .unwrap_err()
            .to_string()
            .contains("exceeds limit"));
        assert_eq!(rfc_date("Thu, 01 Jan 1970 00:00:00 +0000"), Some(0));
        assert_eq!(rfc_date("01 Jan 1970 zone missing"), None);
    }
}

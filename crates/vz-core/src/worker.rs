//! Bounded framed JSON and process supervision.
use crate::pipeline::Page;
use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
pub const MAX_FRAME: usize = 32 * 1024 * 1024;
pub const MEMORY_BYTES: u64 = 1536 * 1024 * 1024;
pub const OFFICE_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;
// Leave committed-memory headroom for the 10 ms supervisor poll on Windows.
// The watchdog must refuse before the job object denies a parser allocation.
#[cfg(windows)]
const WINDOWS_WATCHDOG_MARGIN_BYTES: u64 = 64 * 1024 * 1024;
// Pinned PDFium chromium/8111 core/fxcrt/fx_memory.cpp:
// FX_OutOfMemoryTerminate raises 0xe0000008 on Windows.
// https://pdfium.googlesource.com/pdfium/+/refs/heads/chromium/8111/core/fxcrt/fx_memory.cpp
#[cfg(any(windows, test))]
fn windows_memory_refusal(code: Option<i32>, projection: bool) -> bool {
    code.is_some_and(|code| match code as u32 {
        0xc0000017 | 0xc000009a => true,
        0xe0000008 => projection,
        _ => false,
    })
}

#[derive(Serialize, Deserialize)]
pub struct OfficeJob {
    pub name: String,
    pub output: PathBuf,
    pub edits: std::collections::BTreeMap<String, crate::office::Edit>,
    pub readback: bool,
    #[serde(default)]
    pub sanitized_input: bool,
    #[serde(default)]
    pub chart_sources: crate::office::ChartSources,
}
#[derive(Serialize, Deserialize)]
pub struct ProjectionJob {
    pub kind: String,
    pub output: PathBuf,
}
#[derive(Serialize, Deserialize)]
pub struct ReadbackJob {
    pub name: String,
    pub output: PathBuf,
    pub identity_terms: Vec<String>,
}
#[derive(Serialize, Deserialize)]
pub struct GenerationReadback {
    pub doc_id: String,
    pub source_path: String,
    pub source_hash: String,
}
#[derive(Serialize, Deserialize)]
pub struct Request {
    pub path: PathBuf,
    pub pdfium: Option<PathBuf>,
    #[serde(default)]
    pub office: Option<OfficeJob>,
    #[serde(default)]
    pub projection: Option<ProjectionJob>,
    #[serde(default)]
    pub readback: Option<ReadbackJob>,
    #[serde(default)]
    pub generation_readback: Option<GenerationReadback>,
}

#[derive(Serialize, Deserialize)]
pub struct EstateRequest {
    pub estate: crate::estate_inventory::ExtractionJob,
}

// Keep the request inline to avoid an extra allocation when decoding it.
#[allow(clippy::large_enum_variant)]
#[derive(Deserialize)]
#[serde(untagged)]
pub enum IncomingRequest {
    EstateScan(EstateScanRequest),
    Estate(EstateRequest),
    SearchOrSale(Box<Request>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstateScanRequest {
    pub estate_scan: crate::estate_scan::EstateScanJob,
}

pub fn run_estate_scan(
    worker: &Path,
    job: crate::estate_scan::EstateScanJob,
    check: impl Fn() -> Result<()>,
) -> Result<crate::estate_scan::EstateScanResult> {
    run_estate_scan_supervised(worker, job, check, group_resident_bytes)
}

#[cfg(feature = "test-support")]
pub fn run_estate_scan_with_group_sample(
    worker: &Path,
    job: crate::estate_scan::EstateScanJob,
    check: impl Fn() -> Result<()>,
    group_sample: impl Fn(u32) -> Option<u64>,
) -> Result<crate::estate_scan::EstateScanResult> {
    run_estate_scan_supervised(worker, job, check, group_sample)
}

fn run_estate_scan_supervised(
    worker: &Path,
    job: crate::estate_scan::EstateScanJob,
    check: impl Fn() -> Result<()>,
    group_sample: impl Fn(u32) -> Option<u64>,
) -> Result<crate::estate_scan::EstateScanResult> {
    use crate::estate_scan::WorkerResult;
    anyhow::ensure!(
        cfg!(all(
            target_os = "macos",
            target_arch = "aarch64",
            debug_assertions
        )),
        "Estate scanner requires the offline Apple Silicon worker"
    );
    let request = EstateScanRequest { estate_scan: job };
    let mut frame = Vec::new();
    write_frame(&mut frame, &request)?;
    let (output, peak): (WorkerResult, _) = supervise(
        command(worker),
        Supervision {
            memory_bytes: MEMORY_BYTES,
            watchdog_bytes: MEMORY_BYTES,
            office_label: Some("estate scan"),
            projection: true,
            estate_scan: true,
            #[cfg(windows)]
            pdfium_memory_status: false,
        },
        move |writer| Ok(writer.write_all(&frame)?),
        Duration::from_secs(120),
        true,
        check,
        group_sample,
    )?;
    match output {
        WorkerResult::Complete(output) => request.estate_scan.checked_result(output, peak),
        WorkerResult::RuntimeUnavailable => bail!("ESTATE_SCAN_RUNTIME_UNAVAILABLE"),
        WorkerResult::MemoryLimit => bail!("ESTATE_SCAN_MEMORY_LIMIT"),
        WorkerResult::InvalidOutput => bail!("ESTATE_SCAN_INVALID_OUTPUT"),
    }
}

pub fn read_estate_message(reader: impl Read) -> Result<Vec<u8>> {
    read_bounded_bytes(reader, crate::estate_mail::MAX_MESSAGE_BYTES)
}

pub fn run_estate(
    worker: &Path,
    job: crate::estate_inventory::ExtractionJob,
    message: Option<Vec<u8>>,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    anyhow::ensure!(worker.is_file(), "Inventory parser worker is unavailable");
    let mut header = Vec::new();
    write_frame(&mut header, &EstateRequest { estate: job })?;
    if let Some(message) = &message {
        anyhow::ensure!(
            message.len() <= crate::estate_mail::MAX_MESSAGE_BYTES,
            "Message exceeds 16 MiB"
        );
    }
    run_supervised(
        command(worker),
        Supervision {
            memory_bytes: MEMORY_BYTES,
            watchdog_bytes: MEMORY_BYTES,
            office_label: Some("inventory"),
            projection: true,
            estate_scan: false,
            #[cfg(windows)]
            pdfium_memory_status: true,
        },
        move |writer| {
            writer.write_all(&header)?;
            if let Some(message) = message {
                writer.write_all(&(message.len() as u32).to_le_bytes())?;
                writer.write_all(&message)?;
            }
            Ok(())
        },
        Duration::from_secs(120),
        cfg!(target_os = "macos"),
        check,
    )
    .and_then(|(response, _)| response_pages(response))
    .map(|_| ())
}
impl Request {
    pub fn memory_bytes(&self) -> u64 {
        if self.projection.as_ref().is_some_and(|j| j.kind == "pdf")
            || self.office_label().is_none()
        {
            MEMORY_BYTES
        } else {
            OFFICE_MEMORY_BYTES
        }
    }
    pub fn office_label(&self) -> Option<&str> {
        if let Some(job) = &self.readback {
            return Some(&job.name);
        }
        if let Some(job) = &self.projection {
            return Some(&job.kind);
        }
        if let Some(job) = &self.office {
            return Some(&job.name);
        }
        self.path
            .extension()
            .and_then(|s| s.to_str())
            .filter(|s| {
                ["docx", "xlsx", "pptx"]
                    .iter()
                    .any(|ext| s.eq_ignore_ascii_case(ext))
            })
            .and_then(|_| self.path.to_str())
    }
}
#[derive(Serialize, Deserialize)]
pub struct Response {
    pub pages: Vec<Page>,
    pub error: Option<String>,
    #[serde(default)]
    pub content_failure: bool,
}
pub fn write_frame<T: Serialize>(mut writer: impl Write, value: &T) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    if data.len() > MAX_FRAME {
        bail!("worker frame exceeds limit");
    }
    writer.write_all(&(data.len() as u32).to_le_bytes())?;
    writer.write_all(&data)?;
    writer.flush()?;
    Ok(())
}
pub fn read_frame<T: DeserializeOwned>(reader: impl Read) -> Result<T> {
    Ok(serde_json::from_slice(&read_bounded_bytes(
        reader, MAX_FRAME,
    )?)?)
}

pub(crate) fn read_single_frame<T: DeserializeOwned>(mut reader: impl Read) -> Result<T> {
    let reply = read_frame(&mut reader)?;
    anyhow::ensure!(
        reader.read(&mut [0])? == 0,
        "Unexpected bytes after worker frame"
    );
    Ok(reply)
}

fn read_bounded_bytes(mut reader: impl Read, max: usize) -> Result<Vec<u8>> {
    let mut prefix = [0; 4];
    reader.read_exact(&mut prefix)?;
    let length = u32::from_le_bytes(prefix) as usize;
    if length > max {
        bail!("worker frame exceeds limit");
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}
#[cfg(test)]
thread_local! {
    pub(crate) static WORKER_REQUESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
pub fn executable() -> Result<PathBuf> {
    #[cfg(test)]
    WORKER_REQUESTS.with(|count| count.set(count.get() + 1));
    let name = if cfg!(windows) {
        "vz-parser-worker.exe"
    } else {
        "vz-parser-worker"
    };
    let current = std::env::current_exe()?;
    let directory = current.parent().context("executable directory")?;
    // Integration tests live in target/{profile}/deps; production binaries
    // remain siblings in the installation directory.
    let directory = if directory.file_name().is_some_and(|n| n == "deps") {
        directory.parent().context("profile directory")?
    } else {
        directory
    };
    Ok(directory.join(name))
}
pub fn run(worker: &Path, request: &Request, timeout: Duration) -> Result<Vec<Page>> {
    // sandbox-exec itself may spawn even when the actual worker is missing.
    anyhow::ensure!(
        worker.is_file(),
        "parser worker missing: {}",
        worker.display()
    );
    run_command(command(worker), request, timeout, cfg!(target_os = "macos"))
}

pub fn run_cancellable(
    worker: &Path,
    request: &Request,
    timeout: Duration,
    check: impl Fn() -> Result<()>,
) -> Result<Vec<Page>> {
    anyhow::ensure!(
        worker.is_file(),
        "parser worker missing: {}",
        worker.display()
    );
    run_command_checked(
        command(worker),
        request,
        timeout,
        cfg!(target_os = "macos"),
        check,
    )
}

fn run_command(
    cmd: Command,
    request: &Request,
    timeout: Duration,
    sandboxed: bool,
) -> Result<Vec<Page>> {
    run_command_checked(cmd, request, timeout, sandboxed, || Ok(()))
}

#[cfg(test)]
pub(crate) fn crashed_readback(request: &Request, timeout: Duration) -> Result<Vec<Page>> {
    #[cfg(windows)]
    let mut cmd = Command::new("cmd.exe");
    #[cfg(windows)]
    cmd.args(["/D", "/C", "more >nul & exit /B 79"]);
    #[cfg(not(windows))]
    let mut cmd = Command::new("/bin/sh");
    #[cfg(not(windows))]
    cmd.args(["-c", "cat >/dev/null; exit 79"]);
    run_command(cmd, request, timeout, false)
}
fn run_command_checked(
    cmd: Command,
    request: &Request,
    timeout: Duration,
    sandboxed: bool,
    check: impl Fn() -> Result<()>,
) -> Result<Vec<Page>> {
    run_command_with_watchdog(
        cmd,
        request,
        timeout,
        sandboxed,
        check,
        request.memory_bytes(),
    )
}

/// Test-only seam: exercise the real supervisor below the OS allocation cap.
/// The shipping entry points use the production watchdog threshold.
#[cfg(feature = "test-support")]
pub fn run_with_watchdog_limit(
    worker: &Path,
    request: &Request,
    timeout: Duration,
    watchdog_bytes: u64,
) -> Result<Vec<Page>> {
    run_command_with_watchdog(
        command(worker),
        request,
        timeout,
        cfg!(target_os = "macos"),
        || Ok(()),
        watchdog_bytes,
    )
}

fn run_command_with_watchdog(
    cmd: Command,
    request: &Request,
    timeout: Duration,
    sandboxed: bool,
    check: impl Fn() -> Result<()>,
    memory_limit: u64,
) -> Result<Vec<Page>> {
    let mut frame = Vec::new();
    write_frame(&mut frame, request)?;
    run_supervised(
        cmd,
        Supervision {
            memory_bytes: request.memory_bytes(),
            watchdog_bytes: memory_limit,
            office_label: request.office_label(),
            projection: request.projection.is_some() || request.readback.is_some(),
            estate_scan: false,
            #[cfg(windows)]
            pdfium_memory_status: request.projection.is_some(),
        },
        move |writer| Ok(writer.write_all(&frame)?),
        timeout,
        sandboxed,
        check,
    )
    .and_then(|(response, _)| response_pages(response))
}

struct Supervision<'a> {
    memory_bytes: u64,
    watchdog_bytes: u64,
    office_label: Option<&'a str>,
    projection: bool,
    estate_scan: bool,
    #[cfg(windows)]
    pdfium_memory_status: bool,
}

fn run_supervised<T: DeserializeOwned + Send + 'static>(
    cmd: Command,
    limits: Supervision<'_>,
    write_request: impl FnOnce(&mut std::process::ChildStdin) -> Result<()> + Send + 'static,
    timeout: Duration,
    sandboxed: bool,
    check: impl Fn() -> Result<()>,
) -> Result<(T, u64)> {
    supervise(
        cmd,
        limits,
        write_request,
        timeout,
        sandboxed,
        check,
        group_resident_bytes,
    )
}

fn supervise<T: DeserializeOwned + Send + 'static>(
    mut cmd: Command,
    limits: Supervision<'_>,
    write_request: impl FnOnce(&mut std::process::ChildStdin) -> Result<()> + Send + 'static,
    timeout: Duration,
    sandboxed: bool,
    check: impl Fn() -> Result<()>,
    group_sample: impl Fn(u32) -> Option<u64>,
) -> Result<(T, u64)> {
    let Supervision {
        memory_bytes,
        watchdog_bytes: memory_limit,
        office_label,
        projection,
        estate_scan,
        #[cfg(windows)]
        pdfium_memory_status,
    } = limits;
    #[cfg(windows)]
    let memory_limit = memory_limit.min(memory_bytes.saturating_sub(WINDOWS_WATCHDOG_MARGIN_BYTES));
    #[cfg(all(unix, test))]
    {
        use std::os::unix::process::CommandExt;
        // Unit tests launch shell fixtures from a multithreaded libtest process.
        // pre_exec forces fork and can trip macOS libSystem's atfork os_once
        // guard before exec. The equivalent process group attribute allows
        // posix_spawn; keep the shipping supervisor unchanged in this test fix.
        cmd.process_group(0);
    }
    #[cfg(all(unix, not(test)))]
    {
        use std::os::unix::process::CommandExt;
        // A parser and its OCR descendants form one killable process group.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.env_clear();
    // Windows needs SystemRoot to load OS DLLs. No credentials, home, proxy or PATH.
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", root);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("start parser worker")?;
    let mut stderr = child.stderr.take().context("worker stderr")?;
    let (diagnostic_tx, diagnostic_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut diagnostic = Vec::new();
        let mut buffer = [0; 4096];
        while let Ok(size) = stderr.read(&mut buffer) {
            if size == 0 {
                break;
            }
            let retain = size.min(4096 - diagnostic.len());
            diagnostic.extend_from_slice(&buffer[..retain]);
        }
        let _ = diagnostic_tx.send(diagnostic);
    });
    #[cfg(windows)]
    let _job = windows_limit(&child, memory_bytes)?;
    let mut stdin = child.stdin.take().context("worker stdin")?;
    // A wrapper can exit before consuming the request. Inspect its status and
    // stdout before classifying a broken pipe as a document failure.
    let sender_thread = std::thread::spawn(move || write_request(&mut stdin));
    let stdout = child.stdout.take().context("worker stdout")?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        let no_response_bytes = matches!(stdout.fill_buf(), Ok([]));
        let response = if estate_scan {
            read_single_frame::<T>(stdout)
                .map_err(|_| anyhow::anyhow!("Invalid estate scan worker frame"))
        } else {
            read_frame::<T>(stdout)
        };
        let _ = sender.send((no_response_bytes, response));
    });
    let start = Instant::now();
    let mut last_usage = 0;
    let mut peak_usage = 0;
    let mut missed_samples = 0;
    let memory_prefix = if projection { "PROJECTION" } else { "OFFICE" };
    loop {
        if let Err(error) = check() {
            let _ = terminate(&mut child);
            let _ = child.wait();
            let _ = sender_thread.join();
            return Err(error);
        }
        if let Some(status) = child.try_wait()? {
            // A descendant can keep stdout open after the worker exits. The
            // whole group goes with the worker, and collection stays bounded.
            let _ = terminate(&mut child);
            let request_error = sender_thread
                .join()
                .map_err(|_| anyhow::anyhow!("worker request writer panicked"))?
                .err();
            let remaining = timeout
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(250));
            let response = receiver
                .recv_timeout(remaining)
                .map_err(|_| anyhow::anyhow!("worker response not received in time"));
            if !status.success() {
                let diagnostic = diagnostic_rx
                    .recv_timeout(Duration::from_millis(100))
                    .unwrap_or_default();
                if let Some(label) = office_label {
                    if diagnostic
                        .windows(b"memory allocation of ".len())
                        .any(|w| w == b"memory allocation of ")
                        && diagnostic
                            .windows(b"bytes failed".len())
                            .any(|w| w == b"bytes failed")
                    {
                        return Err(crate::failures::content(format!("{memory_prefix}_MEMORY_LIMIT_EXCEEDED: {label}: hard cap {memory_bytes} bytes; last observed {last_usage} bytes; allocation denied")));
                    }
                }
                #[cfg(windows)]
                if let Some(label) = office_label {
                    if windows_memory_refusal(status.code(), pdfium_memory_status) {
                        return Err(crate::failures::content(format!("{memory_prefix}_MEMORY_LIMIT_EXCEEDED: {label}: hard cap {memory_bytes} bytes; last observed {last_usage} bytes; allocation denied")));
                    }
                }
                if sandboxed
                    && status.code().is_some_and(|code| (64..=78).contains(&code))
                    && response.as_ref().is_ok_and(|(empty, _)| *empty)
                {
                    bail!("parser sandbox failed to start the worker: {status}");
                }
                return Err(crate::failures::content(format!(
                    "worker crashed: {status}"
                )));
            }
            if let Some(error) = request_error {
                return Err(crate::failures::content(format!(
                    "worker request failed: {error:#}"
                )));
            }
            if estate_scan && peak_usage == 0 && missed_samples != 0 {
                bail!("ESTATE_SCAN_MEMORY_ACCOUNTING_UNAVAILABLE");
            }
            let response = response
                .and_then(|(_, r)| r)
                .map_err(|e| crate::failures::content(format!("worker response failed: {e:#}")))?;
            return Ok((response, peak_usage));
        }
        let usage = if estate_scan {
            group_sample(child.id())
        } else {
            Some(resident_bytes(child.id()))
        };
        if let Some(usage) = usage {
            last_usage = usage;
            missed_samples = 0;
        } else {
            // A child can exit between enumeration and its RSS read.
            // Retry on the next poll, but bound unaccounted execution.
            missed_samples += 1;
            if missed_samples == 3 {
                terminate(&mut child)?;
                child.wait()?;
                let _ = sender_thread.join();
                bail!("ESTATE_SCAN_MEMORY_ACCOUNTING_UNAVAILABLE");
            }
        }
        peak_usage = peak_usage.max(last_usage);
        if last_usage > memory_limit {
            let usage = last_usage;
            terminate(&mut child)?;
            child.wait()?;
            let _ = sender_thread.join();
            return Err(crate::failures::content(
                if let Some(label) = office_label {
                    format!("{memory_prefix}_MEMORY_LIMIT_EXCEEDED: {}: limit {memory_limit} bytes; last observed {usage} bytes",label)
                } else {
                    "worker resident memory exceeds 1.5 GiB".into()
                },
            ));
        }
        if start.elapsed() >= timeout {
            terminate(&mut child)?;
            child.wait()?;
            let _ = sender_thread.join();
            let prefix = if projection {
                "PROJECTION_RESOURCE_LIMIT: "
            } else {
                ""
            };
            return Err(crate::failures::content(format!(
                "{prefix}worker timeout after {}ms",
                timeout.as_millis()
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
fn response_pages(response: Response) -> Result<Vec<Page>> {
    if let Some(error) = response.error {
        return Err(if response.content_failure {
            crate::failures::content(error)
        } else {
            anyhow::anyhow!(error)
        });
    }
    Ok(response.pages)
}

#[cfg(target_os = "macos")]
fn group_resident_bytes(group: u32) -> Option<u64> {
    unsafe extern "C" {
        fn proc_listpids(kind: u32, kind_info: u32, buffer: *mut libc::c_void, size: i32) -> i32;
    }
    const PROC_PGRP_ONLY: u32 = 2;
    let mut pids = [0i32; 32];
    let capacity = std::mem::size_of_val(&pids) as i32;
    let bytes = unsafe { proc_listpids(PROC_PGRP_ONLY, group, pids.as_mut_ptr().cast(), capacity) };
    if bytes <= 0 || bytes > capacity || bytes % std::mem::size_of::<i32>() as i32 != 0 {
        return None;
    }
    if bytes == capacity {
        return Some(u64::MAX);
    }
    let pids = &pids[..bytes as usize / std::mem::size_of::<i32>()];
    if !pids.contains(&(group as i32)) {
        return None;
    }
    pids.iter().try_fold(0u64, |total, &pid| {
        let rss = resident_bytes(pid.try_into().ok()?);
        (pid > 0 && rss > 0).then_some(total.saturating_add(rss))
    })
}

#[cfg(not(target_os = "macos"))]
fn group_resident_bytes(_group: u32) -> Option<u64> {
    None
}

pub fn command(worker: &Path) -> Command {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.args(["-p", "(version 1)(allow default)(deny network*)"]);
        cmd.arg(worker);
        cmd
    }
    #[cfg(not(target_os = "macos"))]
    {
        let cmd = Command::new(worker);
        #[cfg(windows)]
        let cmd = {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut cmd = cmd;
            cmd.creation_flags(CREATE_NO_WINDOW);
            cmd
        };
        cmd
    }
}
/// Called before reading the request, before a parser can allocate memory.
pub fn apply_memory_limit() -> Result<()> {
    apply_memory_limit_bytes(MEMORY_BYTES)
}
pub fn apply_office_memory_limit() -> Result<()> {
    apply_memory_limit_bytes(OFFICE_MEMORY_BYTES)
}
fn apply_memory_limit_bytes(bytes: u64) -> Result<()> {
    let _ = bytes;
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let limit = libc::rlimit {
            rlim_cur: bytes,
            rlim_max: bytes,
        };
        // macOS rejects RLIMIT_AS. Use its heap limit plus the parent RSS watchdog.
        if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
            bail!(
                "cannot set worker memory limit: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(())
}
#[cfg(windows)]
fn windows_limit(child: &std::process::Child, bytes: u64) -> Result<impl Drop> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{Foundation::CloseHandle, System::JobObjects::*};
    struct Job(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    unsafe {
        let job = Job(CreateJobObjectW(std::ptr::null(), std::ptr::null()));
        if job.0.is_null() {
            bail!("create worker job failed");
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        info.ProcessMemoryLimit = bytes as usize;
        if SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            &info as *const _ as _,
            std::mem::size_of_val(&info) as u32,
        ) == 0
            || AssignProcessToJobObject(job.0, child.as_raw_handle() as _) == 0
        {
            bail!("assign worker memory job failed");
        }
        Ok(job)
    }
}

/// Worker-backed parser implementing the swappable extraction boundary.
pub struct SupervisedParser {
    pub executable: PathBuf,
    pub timeout: Duration,
}
impl crate::Parser for SupervisedParser {
    fn parse(&self, request: &Request) -> crate::ComponentResult<Vec<Page>> {
        run(&self.executable, request, self.timeout).map_err(|e| format!("{e:#}"))
    }
}

fn terminate(child: &mut std::process::Child) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        if unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) } == 0 {
            return Ok(());
        }
    }
    child.kill()
}
#[cfg(target_os = "macos")]
fn resident_bytes(pid: u32) -> u64 {
    #[repr(C)]
    struct TaskInfo {
        virtual_size: u64,
        resident_size: u64,
        times: [u64; 4],
        counters: [i32; 12],
    }
    unsafe extern "C" {
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut std::ffi::c_void,
            size: i32,
        ) -> i32;
    }
    let mut info = TaskInfo {
        virtual_size: 0,
        resident_size: 0,
        times: [0; 4],
        counters: [0; 12],
    };
    let size = std::mem::size_of::<TaskInfo>() as i32;
    let got = unsafe { proc_pidinfo(pid as i32, 4, 0, &mut info as *mut _ as _, size) };
    if got == size {
        info.resident_size
    } else {
        0
    }
}
#[cfg(target_os = "linux")]
fn resident_bytes(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/statm"))
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .unwrap_or(0)
        * unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 }
}
#[cfg(windows)]
fn resident_bytes(pid: u32) -> u64 {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
            Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ},
        },
    };
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if process.is_null() {
            return 0;
        }
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        let size = std::mem::size_of_val(&counters) as u32;
        counters.cb = size;
        let ok = K32GetProcessMemoryInfo(process, &mut counters as *mut _ as _, size);
        CloseHandle(process);
        if ok != 0 {
            counters.PrivateUsage as u64
        } else {
            0
        }
    }
}
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn resident_bytes(_pid: u32) -> u64 {
    0
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn estate_scan_supervisor_reaps_group_on_cancel_memory_accounting_and_timeout() {
        for cause in ["cancel", "memory", "accounting", "timeout"] {
            let scratch = tempfile::tempdir().unwrap();
            let marker = scratch.path().join("pids");
            let mut cmd = Command::new("/usr/bin/sandbox-exec");
            cmd.args([
                "-p",
                "(version 1)(allow default)(deny network*)",
                "/bin/sh",
                "-c",
                r#"/usr/bin/perl -e '$bytes = chr(42) x $ARGV[0]; sleep 20' "$2" &
                   sub=$!; echo "$$ $sub" > "$1"; wait"#,
                "estate-supervisor-fixture",
                marker.to_str().unwrap(),
                if cause == "memory" { "100663296" } else { "1" },
            ]);
            let missed_samples = std::cell::Cell::new(0);
            let result: Result<(Response, u64)> = supervise(
                cmd,
                Supervision {
                    memory_bytes: MEMORY_BYTES,
                    watchdog_bytes: if cause == "memory" {
                        64 * 1024 * 1024
                    } else {
                        MEMORY_BYTES
                    },
                    office_label: Some("estate scan"),
                    projection: true,
                    estate_scan: true,
                },
                |_| Ok(()),
                Duration::from_secs(if cause == "timeout" { 1 } else { 6 }),
                true,
                || {
                    if cause == "cancel" && marker.is_file() {
                        bail!("fixture cancelled");
                    }
                    Ok(())
                },
                |pid| {
                    if cause == "accounting" && marker.is_file() {
                        missed_samples.set(missed_samples.get() + 1);
                        return None;
                    }
                    group_resident_bytes(pid)
                },
            );
            let expected = match cause {
                "cancel" => "fixture cancelled",
                "memory" => "MEMORY_LIMIT_EXCEEDED",
                "accounting" => "ESTATE_SCAN_MEMORY_ACCOUNTING_UNAVAILABLE",
                _ => "worker timeout",
            };
            let error = result.err().unwrap().to_string();
            assert!(error.contains(expected), "{cause}: {error}");
            if cause == "accounting" {
                assert_eq!(missed_samples.get(), 3);
            }
            let pids = std::fs::read_to_string(marker).unwrap();
            assert_eq!(pids.split_whitespace().count(), 2);
            for pid in pids
                .split_whitespace()
                .map(|pid| pid.parse::<u32>().unwrap())
            {
                let deadline = Instant::now() + Duration::from_secs(2);
                while resident_bytes(pid) != 0 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(resident_bytes(pid), 0, "{cause}: process {pid} survived");
            }
        }
    }

    fn failed_command(script: &str, sandboxed: bool) -> anyhow::Error {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        run_command(
            cmd,
            &Request {
                path: "source.txt".into(),
                pdfium: None,
                office: None,
                projection: None,
                generation_readback: None,
                readback: None,
            },
            Duration::from_secs(5),
            sandboxed,
        )
        .unwrap_err()
    }

    #[test]
    fn sandbox_sysexits_without_response_are_infrastructure() {
        for code in 64..=78 {
            let error = failed_command(&format!("cat >/dev/null; exit {code}"), true);
            assert!(!crate::failures::is_content(&error), "{error:#}");
            assert!(error
                .to_string()
                .starts_with("parser sandbox failed to start the worker: "));
        }
        // Also cover a wrapper that exits before reading the request.
        assert!(!crate::failures::is_content(&failed_command(
            "exit 71", true
        )));
    }

    #[test]
    fn descendant_holding_stdout_does_not_outlast_the_worker() {
        // stdin closed before the request (forcing BrokenPipe when the write
        // loses the race), and a descendant keeps stdout open after exit.
        for (code, content) in [(71, false), (1, true)] {
            let start = Instant::now();
            let error = failed_command(&format!("exec 0<&-; /bin/sleep 5 & exit {code}"), true);
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "{:?}",
                start.elapsed()
            );
            assert_eq!(crate::failures::is_content(&error), content, "{error:#}");
        }
    }

    #[test]
    fn other_worker_exits_remain_content_failures() {
        for script in [
            "cat >/dev/null; exit 0",
            "cat >/dev/null; exit 1",
            "cat >/dev/null; exit 63",
            "cat >/dev/null; exit 79",
            "cat >/dev/null; kill -KILL $$",
            "cat >/dev/null; printf x; exit 71",
        ] {
            let error = failed_command(script, true);
            assert!(crate::failures::is_content(&error), "{error:#}");
        }
        let error = failed_command("cat >/dev/null; exit 71", false);
        assert!(crate::failures::is_content(&error), "{error:#}");
    }
}

#[cfg(test)]
mod windows_memory_tests {
    use super::windows_memory_refusal;

    #[test]
    fn projection_pdfium_oom_status_is_a_memory_refusal() {
        for projection in [false, true] {
            for code in [0xc0000017_u32, 0xc000009a] {
                assert!(windows_memory_refusal(Some(code as i32), projection));
            }
            assert_eq!(
                windows_memory_refusal(Some(0xe0000008_u32 as i32), projection),
                projection
            );
            for code in [None, Some(0), Some(1), Some(0xc0000005_u32 as i32)] {
                assert!(!windows_memory_refusal(code, projection));
            }
        }
    }
}

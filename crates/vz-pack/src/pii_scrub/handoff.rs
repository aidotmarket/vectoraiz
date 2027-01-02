use super::*;
use anyhow::Context;
use rustix::fs::{self as at, AtFlags, Mode as Permissions, OFlags};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
};
use vz_core::estate_inventory::open_inventory_source;

const GUIDE: &str = "WORK_WITH_MY_AI.md";
const CONFIG: &str = "ai-config.json";
const MAX_CONFIG: u64 = 1024 * 1024;
pub const LIVE_PROMPT: &str = "Read ~/.vectoraiz/WORK_WITH_MY_AI.md and connect to ~/.vectoraiz/control.sock to help me configure and run vectorAIz.";
const PROMPT: &str = "Read ~/.vectoraiz/WORK_WITH_MY_AI.md to see how vectorAIz works on my Mac. Ask me the short questions needed to set up my data cleaning and replacement policy, then save the finished configuration to ~/.vectoraiz/ai-config.json so vectorAIz fills everything in.";

#[derive(Serialize)]
pub struct Guide {
    pub guide_path: PathBuf,
    config_path: PathBuf,
    prompt: &'static str,
    pub guide_markdown: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub selected_sources: Vec<PathBuf>,
    pub output_folder: PathBuf,
    pub policy: PiiScrubPolicy,
}

#[derive(Serialize)]
pub struct Loaded {
    found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    modified_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    config: Option<Config>,
}

pub(super) fn directory(home: &Path, create: bool) -> Result<Option<File>> {
    let home = open_inventory_source(&home.canonicalize()?, true, None)?;
    let mode = Permissions::from_bits_truncate(0o700);
    if create {
        match at::mkdirat(&home, ".vectoraiz", mode) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(error) => return Err(error.into()),
        }
    }
    let dir = match at::openat(
        &home,
        ".vectoraiz",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Permissions::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) if !create => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = dir.metadata()?;
    ensure!(
        metadata.uid() == home.metadata()?.uid(),
        "unsafe_ai_directory"
    );
    if create && metadata.mode() & 0o777 != 0o700 {
        at::fchmod(&dir, mode)?;
    }
    ensure!(dir.metadata()?.mode() & 0o077 == 0, "unsafe_ai_directory");
    Ok(Some(dir))
}

pub(super) fn write_private(dir: &File, name: &str, bytes: &[u8]) -> Result<()> {
    match at::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => ensure!(
            at::FileType::from_raw_mode(stat.st_mode) == at::FileType::RegularFile,
            "unsafe_private_file"
        ),
        Err(rustix::io::Errno::NOENT) => (),
        Err(error) => return Err(error.into()),
    }
    let temp = format!(".{name}-{}", uuid::Uuid::new_v4());
    let mode = Permissions::from_bits_truncate(0o600);
    let mut file = File::from(at::openat(
        dir,
        &temp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
    )?);
    let result = (|| -> Result<()> {
        at::fchmod(&file, mode)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        at::renameat(dir, &temp, dir, name)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = at::unlinkat(dir, &temp, AtFlags::empty());
    }
    result
}

pub fn prepare(home: &Path) -> Result<Guide> {
    let dir = directory(home, true)?.context("ai_directory_missing")?;
    let guide_markdown = markdown();
    write_private(&dir, GUIDE, guide_markdown.as_bytes())?;
    let path = home.join(".vectoraiz");
    Ok(Guide {
        guide_path: path.join(GUIDE),
        config_path: path.join(CONFIG),
        prompt: PROMPT,
        guide_markdown,
    })
}

pub fn markdown() -> String {
    format!(
        r#"# Work with my AI

vectorAIz cleans local CSV, text, spreadsheets, Office documents and PDFs. It previews replacements, exports clean copies to a separate folder and checks the output. Search indexing and model downloads are optional. Keep the data local. Use the live API only for actions I request. Ask before exporting, downloading models or replacing an existing index. Never inspect source files directly or send samples to a service.

## Live local control

In vectorAIz, open Prepare Data and click Work with my AI to reach Connect to My AI. Use HTTP/1.1 over the private Unix socket only.

    curl -sS --unix-socket ~/.vectoraiz/control.sock http://localhost/v1/guide

POST /v1/authorize with {{"agent_name":"Assistant","summary":"Configure cleaning and preview the selected files"}}. Ask me to click Allow AI Control. Poll GET /v1/authorize/REQUEST_ID?wait=true (up to 25 seconds per call). Stop if denied. Keep the approved token in memory only. Do not log, save or share it. The session expires after two hours or on Disconnect.

Send Authorization: Bearer TOKEN on each remaining request. Use JSON with Content-Length (maximum 1 MiB) for POST. Include an explanation of 1–500 characters on each action except disconnect. It appears live in vectorAIz. Wait for each action to finish before sending the next one.

- GET /v1/state returns view, selected sources, file counts, output folder, policy, preview summary, receipt, library and model status, agent and recent activity.
- POST /v1/navigate with view Prepare Data, Manage Data, Published Data, Search, Connect to My AI or Settings. The legacy aliases Home, Clean data, Library, Ask and AI apps remain accepted.
  Supply an optional tab for Manage Data (Raw, Fixed or Published) or Settings (Install Models, Prerequisites & Connections or General & About).
- POST /v1/sources with sources (nonempty array of absolute paths) and optional output_folder (separate empty folder). Use real paths without symlinks. Omitting the output preserves the current choice. Changing sources clears column_actions.
- POST /v1/policy with any subset of the fields below, e.g. {{"mode":"relational_tokens","locale":"en-GB","explanation":"Keep repeated names linkable across files."}}. Supplied fields replace their previous values.
- POST /v1/preview with explanation only. Review the dataset counts, column keys, entity counts and warnings with me. Sample values stay in the app. Refresh after changing inputs or policy.
- POST /v1/scrub with explanation only. Use the current preview to write clean copies and return a provenance receipt. Check zero_leak_readback_passed and remaining_leaks_count.
- POST /v1/library/index with explanation only. Downloads the search model if needed and indexes the selected folder or files. A replacement index may require my confirmation.
- GET /v1/library/stages returns Raw, Fixed and Published summaries. The SQL-only needs_attention_recorded_count covers recorded failures, skips and verification issues including kept columns. Use GET /v1/catalog/attention for live disk status.
- POST /v1/search (alias /v1/library/search) with query (up to 2000 characters) and explanation requires a verified-clean index built directly from a current readback_passed clean export with zero kept columns and zero allowlist_terms exemptions. Raw, stale, legacy and allowlisted indexes, and indexes of replaced exports, return 409 unverified_index until I re-index an eligible export. Keep search hits private.
- GET /v1/publish/readiness reports preview availability, index verification and the local draft.
- POST /v1/publish/draft with explanation and any of title, brief, description, category and tags prefills a local draft only. Use an empty string to clear a field. I review the package, attest to provenance and rights, click "Prepare listing handoff" and submit on ai.market.
- GET /v1/settings/models reports read-only model readiness. Open Settings → Install Models to manage installations.
- POST /v1/disconnect with {{}} to end control.

- GET /v1/catalog/runs, /v1/catalog/files and /v1/catalog/attention accept offset, limit (up to 200) and search. Files also accepts run_id and filter. GET /v1/catalog/history?key=FILE_ID_OR_SHA256 returns local history, notes and tags. Check verification_scope and kept_columns_count for exclusions.
- POST /v1/catalog/notes with target_kind (run, file or folder), target_key (run ID, content SHA-256 or absolute path), body, optional supersedes_id and explanation. POST /v1/catalog/tags with the same target, tag, optional remove and explanation. Keep notes local. Do not send them to cloud models.

Errors use JSON with an error field. 400 means invalid input, 401 requires authorization, 404 means unknown route or request, 409 means busy or conflicting state, 413 means too large, and 504 means the action timed out. Check state before retrying an export.

## Session paths

After approval, use GET /v1/state to read the selected sources and output folder.

## Ask me four questions

1. Which absolute file or folder paths should I clean, and which separate empty folder should receive the copies?
2. Should repeated people stay linkable across files, or should all people share one label? Which locale fits the data?
3. Which staff, clients, domains, project codes and warehouse IDs must be replaced? Which brands, products or ingredients should stay?
4. Should I strip metadata and comments? Do you want to replace all filenames with anonymous IDs? Are there columns to keep, drop or replace?

## Policy

- mode relational_tokens maps Alice Smith and Bob Lee to [PERSON_001] and [PERSON_002]. category_tags maps both to [PERSON].
- blocklist_terms forces literal matches even inside maria_wh2 or acme_q4_report. It overrides allowlist_terms, which protects phrases such as Nina Ricci and Melissa from automatic detection. Use at most 1024 terms per list, each at most 1024 UTF-8 bytes.
- column_actions maps a preview column key or exact column name to replace, drop or keep. A key takes precedence over a name. Drop removes the column. Keep bypasses replacement. Use an empty object if unsure.
- strip_office_metadata defaults to true and removes hidden authors, company details and comments.
- neutralize_filenames defaults to false. Keep original names and subfolders, scrub personal names and blocklist terms, and add -cleaned before the extension (report-cleaned.csv). Set true for flat anonymous names like dataset-000001.csv.
- locale null selects Auto. Choose a regional format when known.

## File and browser fallback

Write one UTF-8 JSON object under 1 MiB to ~/.vectoraiz/ai-config.json. Use absolute paths without parent components. Include every field. Do not include markdown, comments or extra keys.

~~~json
{schema}
~~~

## Browser AI

If you cannot write local files, return only the finished JSON for me to paste into “Paste JSON from browser AI”. I will review the settings and click Scan & Preview in vectorAIz.
"#,
        schema = include_str!("handoff-schema.json")
    )
}

fn parse(bytes: &[u8]) -> Result<Config> {
    ensure!(bytes.len() as u64 <= MAX_CONFIG, "ai_config_too_large");
    let config: Config =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid_ai_config"))?;
    ensure!(
        !config.selected_sources.is_empty()
            && config
                .selected_sources
                .iter()
                .chain(std::iter::once(&config.output_folder))
                .all(|p| vz_core::estate_inventory::validate_root_path(p).is_ok()),
        "invalid_ai_config"
    );
    validate_policy(&config.policy)?;
    Ok(config)
}

pub fn validate_policy(policy: &PiiScrubPolicy) -> Result<()> {
    ensure!(
        policy
            .column_actions
            .keys()
            .all(|key| !key.trim().is_empty())
            && [&policy.blocklist_terms, &policy.allowlist_terms]
                .iter()
                .all(|terms| terms.len() <= 1024
                    && terms.iter().all(|term| !term.trim().is_empty()
                        && term.len() <= 1024
                        && !term.contains([',', '\n', '\r']))),
        "invalid_ai_config"
    );
    Ok(())
}

pub fn load(home: &Path, pasted: Option<&str>) -> Result<Loaded> {
    if let Some(text) = pasted {
        return Ok(Loaded {
            found: true,
            modified_ms: None,
            config: Some(parse(text.as_bytes())?),
        });
    }
    let missing = Loaded {
        found: false,
        modified_ms: None,
        config: None,
    };
    let Some(dir) = directory(home, false)? else {
        return Ok(missing);
    };
    let file = match at::openat(
        &dir,
        CONFIG,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Permissions::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(missing),
        Err(_) => anyhow::bail!("unsafe_ai_config"),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "unsafe_ai_config");
    ensure!(metadata.len() <= MAX_CONFIG, "ai_config_too_large");
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG + 1).read_to_end(&mut bytes)?;
    let config = parse(&bytes)?;
    let modified_ms = metadata
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis();
    Ok(Loaded {
        found: true,
        modified_ms: Some(modified_ms),
        config: Some(config),
    })
}

#[test]
fn guide_describes_control_boundaries() {
    let guide = markdown();
    for phrase in [
        "POST /v1/navigate",
        "optional tab",
        "Prerequisites & Connections",
        "GET /v1/library/stages",
        "SQL-only needs_attention_recorded_count",
        "POST /v1/search (alias /v1/library/search)",
        "verified-clean index",
        "built directly from a current readback_passed clean export",
        "zero kept columns and zero allowlist_terms exemptions",
        "Raw, stale, legacy and allowlisted indexes",
        "indexes of replaced exports",
        "until I re-index an eligible export",
        "409 unverified_index",
        "GET /v1/publish/readiness",
        "POST /v1/publish/draft",
        "attest to provenance and rights",
        "click \"Prepare listing handoff\" and submit on ai.market",
        "GET /v1/settings/models",
        "read-only model readiness",
    ] {
        assert!(guide.contains(phrase), "{phrase}");
    }
    assert!(!guide.contains("original library text"));
}

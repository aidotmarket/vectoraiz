//! Headless pipeline. Network is used by explicit upload and SFTP export commands.
use anyhow::{Context, Result};
use clap::{Args as _, CommandFactory, FromArgMatches, Parser, Subcommand};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};
use vz_core::{
    engine::{ChatOnly, Engines},
    storage::State,
};
#[derive(Parser)]
#[command(name = "vectoraiz-cli")]
struct Args {
    #[arg(long, default_value = ".vz-index")]
    state: PathBuf,
    #[arg(long, default_value = ".assets")]
    assets: PathBuf,
    #[arg(long, default_value = "spike/fixtures/models.json")]
    models: PathBuf,
    #[arg(long)]
    cpu: bool,
    /// Private store/library/current-generation reference for listing transfers.
    #[arg(long, global = true)]
    review_reference: Option<PathBuf>,
    #[command(subcommand)]
    command: Operation,
}
#[derive(Subcommand)]
enum Operation {
    /// Report listing preview exposure and managed policy without loading models.
    ListingStatus,
    /// Rebuild private delivered bytes and inventory; does not accept the review.
    Preview {
        #[arg(long)]
        store: PathBuf,
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        pack_id: Option<String>,
        #[arg(long)]
        changes: Option<PathBuf>,
        #[arg(long, default_value = "What is the orbital archive retention policy?")]
        query: String,
    },
    BakeoffSearch {
        #[arg(long)]
        questions: PathBuf,
        #[arg(long, default_value_t = 10)]
        top_k: usize,
    },
    BakeoffChat {
        #[arg(long)]
        items: PathBuf,
        #[arg(long, value_parser = ["answer", "cite"])]
        prompt: String,
    },
    Export {
        pack: PathBuf,
        #[arg(long)]
        pack_id: String,
        #[arg(
            long,
            required_unless_present = "sftp",
            conflicts_with = "sftp",
            requires = "staging"
        )]
        folder: Option<PathBuf>,
        #[arg(long, requires = "folder")]
        staging: Option<PathBuf>,
        #[arg(
            long,
            required_unless_present = "folder",
            conflicts_with = "folder",
            requires = "sftp_staging"
        )]
        sftp: Option<String>,
        #[arg(long, requires = "sftp")]
        sftp_staging: Option<String>,
        #[arg(long, requires = "sftp")]
        identity: Option<PathBuf>,
        #[arg(long, requires = "sftp")]
        known_hosts: Option<PathBuf>,
    },
    SelfTest,
    /// Inspect or explicitly accept an immutable purchaser review generation.
    Review {
        #[arg(long)]
        store: PathBuf,
        #[arg(long)]
        current: PathBuf,
        #[arg(long)]
        accept: bool,
    },
    Embed {
        text: String,
    },
    Index {
        folder: PathBuf,
    },
    Search {
        query: String,
        #[arg(long, default_value_t = 5)]
        top_k: usize,
    },
    Ask {
        question: String,
    },
    Pack {
        output: PathBuf,
        #[arg(long, default_value = "What is the orbital archive retention policy?")]
        query: String,
    },
    Upload {
        pack: PathBuf,
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        bucket: String,
        #[arg(long, default_value = "us-east-1")]
        region: String,
        /// Defaults to vz/<reviewed pack UUID>.
        #[arg(long)]
        prefix: Option<String>,
    },
}
fn main() {
    if let Err(error) = run() {
        eprintln!("Error: {error:#}");
        std::process::exit(vz_pack::export::exit_code(&error));
    }
}

const LISTING_HANDOFF: &str = "get-listing-handoff";

#[derive(clap::Args)]
struct HandoffArgs {
    /// JSON draft and destination selection.
    #[arg(long)]
    request: PathBuf,
}

fn command(handoff_available: bool) -> clap::Command {
    let command = Args::command();
    if handoff_available {
        command.subcommand(HandoffArgs::augment_args(
            clap::Command::new(LISTING_HANDOFF)
                .about("Emit a handoff for a current accepted listing review."),
        ))
    } else {
        command
    }
}

fn run() -> Result<()> {
    let policy = vz_pack::listing_policy::system();
    let available = policy.require_preview();
    let matches = command(available.is_ok())
        .try_get_matches()
        .unwrap_or_else(|error| {
            use clap::error::{ContextKind, ContextValue, ErrorKind};
            if error.kind() == ErrorKind::InvalidSubcommand
                && error.get(ContextKind::InvalidSubcommand)
                    == Some(&ContextValue::String(LISTING_HANDOFF.into()))
            {
                if let Err(code) = available {
                    eprintln!("Error: {code}");
                    std::process::exit(vz_pack::export::exit_code(&code.into()));
                }
            }
            error.exit();
        });
    if let Some((LISTING_HANDOFF, handoff)) = matches.subcommand() {
        use vz_pack::{handoff::get_listing_handoff, listing_policy::ListingError};
        policy.require_preview()?;
        let path = matches
            .get_one::<PathBuf>("review_reference")
            .ok_or(ListingError::ReviewRequired)?;
        let reference = read_reference::<vz_pack::listing_commands::ListingReference>(path, 16384)?;
        let library = matches
            .get_one::<PathBuf>("state")
            .expect("CLI state default");
        anyhow::ensure!(
            library.canonicalize()? == reference.library.canonicalize()?,
            "requested library differs from reviewed library"
        );
        let args = HandoffArgs::from_arg_matches(handoff).unwrap_or_else(|error| error.exit());
        let request = read_reference(&args.request, 128 * 1024)?;
        let result = get_listing_handoff(policy, &reference, request)?;
        println!("{}", serde_json::to_string(&result)?);
        return Ok(());
    }
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    policy.refresh();
    if let Operation::ListingStatus = &args.command {
        println!("{}", serde_json::to_string(&policy.status())?);
        return Ok(());
    }
    if let Operation::Preview {
        store,
        source,
        pack_id,
        changes,
        query,
    } = &args.command
    {
        policy.require_preview()?;
        let changes = changes
            .as_ref()
            .map(|path| read_reference(path, 1024 * 1024))
            .transpose()?
            .unwrap_or_default();
        let engines = Engines::load_embedding(&args.assets, &args.models, args.cpu)?;
        let pack_id = pack_id
            .as_ref()
            .map(|id| id.parse())
            .transpose()?
            .unwrap_or_else(uuid::Uuid::new_v4);
        let current = vz_pack::review_build::rebuild(
            store,
            &args.state,
            source,
            pack_id,
            &engines,
            query,
            &changes,
        )?;
        println!(
            "{}",
            serde_json::to_string(&vz_pack::listing_commands::ListingReference {
                store: store.clone(),
                library: args.state.clone(),
                current
            })?
        );
        return Ok(());
    }
    if let Operation::Review {
        store,
        current,
        accept,
    } = &args.command
    {
        // Availability precedes even opening the caller's reference file.
        policy.require_preview()?;
        let current = read_reference(current, 4096)?;
        let review =
            vz_pack::listing_commands::review(policy, store, &args.state, &current, *accept)?;
        println!("{}", serde_json::to_string(&review)?);
        return Ok(());
    }
    let current = if matches!(
        args.command,
        Operation::Pack { .. } | Operation::Upload { .. } | Operation::Export { .. }
    ) {
        policy.require_preview()?;
        let path = args
            .review_reference
            .as_ref()
            .ok_or(vz_pack::listing_policy::ListingError::ReviewRequired)?;
        Some(read_reference::<vz_pack::listing_commands::ListingReference>(path, 16384)?)
    } else {
        None
    };
    if let Operation::Export {
        pack,
        pack_id,
        folder,
        staging,
        sftp,
        sftp_staging,
        identity,
        known_hosts,
    } = &args.command
    {
        let result = if let Some(source) = folder {
            vz_pack::export::folder(
                pack,
                pack_id,
                source,
                staging.as_deref().expect("clap requires staging"),
                current.as_ref(),
            )?
        } else {
            tokio_runtime()?.block_on(vz_pack::export::sftp(
                pack,
                pack_id,
                &vz_pack::export::SftpOptions {
                    target: sftp.clone().expect("clap requires mode"),
                    staging: sftp_staging.clone().expect("clap requires SFTP staging"),
                    identity: identity.clone(),
                    known_hosts: known_hosts.clone(),
                },
                current.as_ref(),
            ))?
        };
        println!("{}", serde_json::to_string(&result)?);
        return Ok(());
    }
    if matches!(args.command, Operation::SelfTest) {
        println!("{}", serde_json::to_string(&vz_core::self_test())?);
        return Ok(());
    }
    if let Operation::Upload {
        pack,
        endpoint,
        bucket,
        region,
        prefix,
    } = &args.command
    {
        let prefix = prefix.clone().unwrap_or_else(|| {
            format!(
                "vz/{}",
                current
                    .as_ref()
                    .expect("listing reference checked")
                    .current
                    .pack_id
            )
        });
        return vz_pack::upload(pack, endpoint, bucket, region, &prefix, current.as_ref());
    }
    if let Operation::BakeoffChat { items, prompt } = &args.command {
        let chat = ChatOnly::load(&args.assets, &args.models, args.cpu)?;
        for item in read_questions(items)? {
            let sources = item["sources"].as_array().context("sources array")?;
            let context = sources
                .iter()
                .map(|s| {
                    Ok(format!(
                        "[{}] {}",
                        s["n"].as_u64().context("source number")?,
                        s["text"].as_str().context("source text")?
                    ))
                })
                .collect::<Result<Vec<_>>>()?
                .join("\n\n");
            let result = chat.measure(
                item["question"].as_str().context("question")?,
                &context,
                prompt == "cite",
            )?;
            let mut value = serde_json::to_value(result)?;
            value["id"] = item.get("id").context("id")?.clone();
            println!("{}", value);
        }
        return Ok(());
    }
    let engines = if matches!(
        args.command,
        Operation::BakeoffSearch { .. }
            | Operation::Index { .. }
            | Operation::Search { .. }
            | Operation::Pack { .. }
    ) {
        Engines::load_embedding(&args.assets, &args.models, args.cpu)?
    } else {
        Engines::load(&args.assets, &args.models, args.cpu)?
    };
    let runtime = tokio_runtime()?;
    runtime.block_on(async {
        match args.command {
            Operation::BakeoffSearch { questions, top_k } => {
                let (state, _) = State::open_index(&args.state, &engines.recipe)?;
                for item in read_questions(&questions)? {
                    let question = item["question"].as_str().context("question")?;
                    let started = std::time::Instant::now();
                    let report = state.search_with_availability(question, &engines.vector(question, true)?, top_k.clamp(1, 100)).await?;
                    let query_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let hits = report.hits.iter().enumerate().map(|(i, h)| Ok(serde_json::json!({"rank": i + 1, "doc_path": report.paths.get(&h.chunk.doc_id).context("hit document")?, "page": h.chunk.page, "chunk_id": h.chunk.chunk_id, "score": h.score}))).collect::<Result<Vec<_>>>()?;
                    println!("{}", serde_json::json!({"id": item.get("id").context("id")?, "hits": hits, "query_ms": query_ms, "unavailable": report.unavailable, "lexical_degraded": !report.lexical_degraded.is_empty()}));
                }
            }
            Operation::Embed { text } => { println!("{}",serde_json::to_string(&serde_json::json!({"embedding":engines.vector(&text,true)?,"recipe":engines.recipe}))?); }
            Operation::Index { folder } => {
                let result = if vz_core::active_index::is_library_root(&args.state) {
                    vz_core::active_index::reindex(&args.state, &folder, &engines, &args.assets,
                        |p| eprintln!("{}", serde_json::to_string(p).unwrap()), || false).await?
                } else {
                    vz_core::active_index::index_explicit(&args.state, &folder, &engines, &args.assets,
                        |p| eprintln!("{}", serde_json::to_string(p).unwrap())).await?
                };
                println!("{}", serde_json::to_string(&result)?);
            }
            Operation::Search { query, top_k } => {
                let (state, _) = State::open_index(&args.state, &engines.recipe)?;
                let report = state
                    .search_with_availability(&query, &engines.vector(&query, true)?, top_k.clamp(1, 100))
                    .await?;
                report.warn_unavailable();
                if !report.lexical_degraded.is_empty() {
                    eprintln!("Keyword search unavailable for some files");
                }
                println!("{}", serde_json::to_string(&report.hits)?);
            }
            Operation::Ask { question } => {
                let (state, _) = State::open_index(&args.state, &engines.recipe)?;
                let hits = state
                    .search(&question, &engines.vector(&question, true)?, 3)
                    .await?;
                let answer = vz_core::index::ask(&engines, &question, &hits, |token| {
                    eprint!("{token}");
                    let _ = std::io::stderr().flush();
                })?;
                eprintln!();
                println!("{}", serde_json::to_string(&answer)?);
            }
            Operation::Pack { output, query } => {
                let manifest = vz_pack::write(&args.state, &engines, &output, &query, current.as_ref())?;
                println!("{}", serde_json::to_string(&manifest)?);
            }
            Operation::ListingStatus
            | Operation::SelfTest
            | Operation::Preview { .. }
            | Operation::Review { .. }
            | Operation::Upload { .. }
            | Operation::BakeoffChat { .. }
            | Operation::Export { .. } => unreachable!(),
        }
        Ok(())
    })
}
fn tokio_runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Runtime::new()?)
}

fn read_reference<T: serde::de::DeserializeOwned>(path: &Path, limit: u64) -> Result<T> {
    anyhow::ensure!(
        std::fs::symlink_metadata(path)?.is_file(),
        "review reference must be a regular file"
    );
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= limit, "review reference size limit");
    Ok(serde_json::from_slice(&bytes)?)
}

fn read_questions(path: &std::path::Path) -> Result<Vec<serde_json::Value>> {
    let text = std::fs::read_to_string(path)?;
    if text.trim_start().starts_with('[') {
        return Ok(serde_json::from_str(&text)?);
    }
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

#[cfg(test)]
mod listing_handoff_tests {
    use super::*;

    #[test]
    fn handoff_absent_from_default_help() {
        assert!(command(false).find_subcommand(LISTING_HANDOFF).is_none());
        assert!(command(true).find_subcommand(LISTING_HANDOFF).is_some());
        let regular = command(false)
            .try_get_matches_from(["vectoraiz-cli", "self-test"])
            .unwrap();
        assert!(matches!(regular.subcommand(), Some(("self-test", _))));
        assert!(!command(false)
            .render_long_help()
            .to_string()
            .contains(LISTING_HANDOFF));
    }
}

//! One request per process. stdout is reserved for the bounded worker protocol.
fn main() {
    let result = vz_core::worker::apply_memory_limit().and_then(|_| {
        use vz_core::worker::IncomingRequest;
        let mut input = std::io::stdin().lock();
        let request = match vz_core::worker::read_frame(&mut input)? {
            IncomingRequest::EstateScan(request) => {
                drop(input);
                // This reply has a separate, closed schema. Never emit Python diagnostics.
                std::process::exit(i32::from(
                    request
                        .estate_scan
                        .run_in_worker(std::io::stdout().lock())
                        .is_err(),
                ));
            }
            IncomingRequest::Estate(request) => {
                anyhow::ensure!(
                    cfg!(debug_assertions),
                    "Estate inventory is unavailable in this worker build"
                );
                let message = if request.estate.expects_message() {
                    Some(vz_core::worker::read_estate_message(&mut input)?)
                } else {
                    None
                };
                return request.estate.extract(message).map(|()| Vec::new());
            }
            IncomingRequest::SearchOrSale(request) => *request,
        };
        drop(input);
        if request.memory_bytes() == vz_core::worker::OFFICE_MEMORY_BYTES {
            vz_core::worker::apply_office_memory_limit()?;
        }
        anyhow::ensure!(
            usize::from(request.projection.is_some())
                + usize::from(request.readback.is_some())
                + usize::from(request.office.is_some())
                + usize::from(request.generation_readback.is_some())
                <= 1,
            "ambiguous worker request"
        );
        if let Some(job) = &request.generation_readback {
            vz_core::storage::readback_staged_generation(&request.path, job).map(|()| Vec::new())
        } else if let Some(job) = &request.readback {
            let input = std::fs::read(&request.path)?;
            let inventory =
                vz_pack::sanitize::inspect_vector_artifact(&job.name, &input, &job.identity_terms)?;
            std::fs::write(
                job.output.join("inventory.json"),
                serde_json::to_vec(&serde_json::json!({"version":1,"inventory":inventory}))?,
            )?;
            Ok(Vec::new())
        } else if let Some(job) = &request.projection {
            anyhow::ensure!(request.office.is_none(), "ambiguous worker request");
            let input = std::fs::read(&request.path)?;
            let projection = vz_core::office::projection::extract_with_pdfium(
                &job.kind,
                &input,
                request.pdfium.as_deref(),
            )?;
            std::fs::write(
                job.output.join("projection.json"),
                serde_json::to_vec(&projection)?,
            )?;
            Ok(Vec::new())
        } else if let Some(job) = &request.office {
            let input = std::fs::read(&request.path)?;
            let report = if job.readback {
                vz_core::office::inspect(&job.name, &input)?
            } else {
                let (bytes, report) = if job.sanitized_input {
                    vz_core::office::edit_with_chart_sources(
                        &job.name,
                        &input,
                        &job.edits,
                        &job.chart_sources,
                    )?
                } else {
                    vz_core::office::rebuild(&job.name, &input, &job.edits)?
                };
                std::fs::write(job.output.join("output.bin"), &bytes)?;
                report
            };
            // The output directory is UUID-owned private staging. Removal
            // values never travel through stdout or a delivered package.
            std::fs::write(job.output.join("report.json"), serde_json::to_vec(&report)?)?;
            Ok(Vec::new())
        } else {
            vz_core::parsers::parse(&request)
        }
    });
    let response = match result {
        Ok(pages) => vz_core::worker::Response {
            pages,
            error: None,
            content_failure: false,
        },
        Err(error) => vz_core::worker::Response {
            pages: Vec::new(),
            content_failure: vz_core::failures::is_content(&error),
            error: Some(format!("{error:#}")),
        },
    };
    if vz_core::worker::write_frame(std::io::stdout().lock(), &response).is_err() {
        std::process::exit(1);
    }
}

mod output;
mod resolve;
mod slots;
mod spool;

use crate::check::{visit_rdb_events_at, RdbCheckFailure};
use crate::cli::RdbMergeOptions;
use crate::constants::RDB_VERSION;
use crate::record::ScanEvent;
use crate::state::{state_now_ms, RdbState};
use slots::SlotSet;
use spool::{PayloadSpool, SortEntry, SortRuns, TempWorkspace};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use versal::key_hash_slot;

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceSummary {
    pub path: PathBuf,
    pub scanned: u64,
    pub selected: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DatabaseSummary {
    pub db: u64,
    pub keys: u64,
    pub expires: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MergeSummary {
    pub sources: Vec<SourceSummary>,
    pub databases: Vec<DatabaseSummary>,
    pub selected_records: u64,
    pub output_records: u64,
    pub identical_duplicates: u64,
    pub resolved_conflicts: u64,
    pub output_bytes: u64,
}

fn temp_io(error: io::Error) -> String {
    format!("Cannot write merge temporary data: {error}")
}

fn format_scan_failure(path: &Path, failure: &RdbCheckFailure) -> String {
    format!(
        "RDB {} at logical offset {}: {}",
        path.display(),
        failure.offset,
        failure.message
    )
}

fn validate_source_version(path: &Path, state: &RdbState) -> Result<(), String> {
    let accepted = match state.signature {
        "VALKEY" => (80..=RDB_VERSION).contains(&state.rdbver),
        "REDIS" => (1..=11).contains(&state.rdbver),
        _ => false,
    };
    if accepted {
        Ok(())
    } else {
        Err(format!(
            "Unsupported RDB version {} ({}) in {}",
            state.rdbver,
            state.signature,
            path.display()
        ))
    }
}

fn validate_output(output: &Path, sources: &[PathBuf]) -> Result<(), String> {
    if output.as_os_str().is_empty() {
        return Err("Output path must not be empty".into());
    }
    if let Some(source) = sources.iter().find(|source| *source == output) {
        return Err(format!(
            "Output file must differ from every source file: {}",
            source.display()
        ));
    }
    match fs::symlink_metadata(output) {
        Ok(_) => Err(format!("Output file {} already exists", output.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Cannot inspect output file {}: {error}",
            output.display()
        )),
    }
}

struct SourceCollector<'a> {
    slots: &'a SlotSet,
    source_index: u64,
    payload: &'a mut PayloadSpool,
    runs: &'a mut SortRuns,
    next_sequence: &'a mut u64,
    selected: &'a mut u64,
}

impl SourceCollector<'_> {
    fn visit(&mut self, event: ScanEvent<'_>) -> Result<(), String> {
        match event {
            ScanEvent::Record(record) => {
                if !self.slots.contains(key_hash_slot(record.key)) {
                    return Ok(());
                }
                *self.selected = self.selected.saturating_add(1);
                let (offset, len) = self.payload.append(record.raw).map_err(temp_io)?;
                let entry = SortEntry {
                    db: record.db,
                    key: record.key.to_vec(),
                    source: self.source_index,
                    sequence: *self.next_sequence,
                    offset,
                    len,
                    expires: record.expire_at_ms.is_some(),
                };
                *self.next_sequence = self
                    .next_sequence
                    .checked_add(1)
                    .ok_or_else(|| "Selected record sequence overflow".to_string())?;
                self.runs.push(entry).map_err(temp_io)
            }
            ScanEvent::Aux { .. } => Ok(()),
            ScanEvent::Function => Err("FUNCTION libraries cannot be merged".into()),
            ScanEvent::ModuleAux => Err("MODULE AUX records cannot be merged".into()),
            ScanEvent::SlotImport => Err("SLOT_IMPORT records cannot be merged".into()),
        }
    }
}

pub fn execute(options: &RdbMergeOptions) -> Result<MergeSummary, String> {
    let slots =
        SlotSet::parse(&options.slots).map_err(|error| format!("Invalid slots: {error}"))?;
    if options.sources.is_empty() {
        return Err("At least one --source is required".into());
    }
    validate_output(&options.output, &options.sources)?;

    let workspace = TempWorkspace::create_near(&options.output).map_err(|error| {
        format!(
            "Cannot create merge workspace for {}: {error}",
            options.output.display()
        )
    })?;
    let payload_path = workspace.dir().join("payload.bin");
    let resolved_path = workspace.dir().join("resolved.bin");
    let output_path = workspace.dir().join("merged.rdb");

    let now_ms = state_now_ms();
    let mut payload = PayloadSpool::create(&payload_path).map_err(temp_io)?;
    let mut sort_runs = SortRuns::new(workspace.dir().to_path_buf());
    let mut next_sequence = 0u64;
    let mut source_summaries = Vec::with_capacity(options.sources.len());

    for (index, source_path) in options.sources.iter().enumerate() {
        let data = fs::read(source_path)
            .map_err(|error| format!("Cannot open file {}: {error}", source_path.display()))?;
        let source_index =
            u64::try_from(index).map_err(|_| "Too many merge source files".to_string())?;
        let mut selected = 0u64;
        let scan_result = {
            let mut collector = SourceCollector {
                slots: &slots,
                source_index,
                payload: &mut payload,
                runs: &mut sort_runs,
                next_sequence: &mut next_sequence,
                selected: &mut selected,
            };
            visit_rdb_events_at(&data, now_ms, &mut |event| collector.visit(event))
        };
        let report = scan_result.map_err(|failure| format_scan_failure(source_path, &failure))?;
        validate_source_version(source_path, &report.state)?;
        source_summaries.push(SourceSummary {
            path: source_path.clone(),
            scanned: report.state.keys,
            selected,
        });
    }

    payload.finish().map_err(temp_io)?;
    let run_paths = sort_runs.finish().map_err(temp_io)?;
    let outcome = resolve::resolve(
        &run_paths,
        &payload_path,
        &resolved_path,
        &options.sources,
        options.on_conflict,
    )?;
    let output_bytes = output::compose(
        &output_path,
        &resolved_path,
        &outcome.segments,
        (now_ms.max(0) as u64) / 1000,
    )?;
    fs::hard_link(&output_path, &options.output).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            format!("Output file {} already exists", options.output.display())
        } else {
            format!(
                "Cannot publish output file {}: {error}",
                options.output.display()
            )
        }
    })?;

    let databases = outcome
        .segments
        .iter()
        .map(|segment| DatabaseSummary {
            db: segment.db,
            keys: segment.keys,
            expires: segment.expires,
        })
        .collect::<Vec<_>>();
    let output_records = databases.iter().map(|database| database.keys).sum();
    let selected_records = source_summaries.iter().map(|source| source.selected).sum();
    Ok(MergeSummary {
        sources: source_summaries,
        databases,
        selected_records,
        output_records,
        identical_duplicates: outcome.identical_duplicates,
        resolved_conflicts: outcome.resolved_conflicts,
        output_bytes,
    })
}

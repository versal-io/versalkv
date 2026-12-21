use super::spool::{MergedRuns, SortEntry};
use crate::cli::RdbMergeConflict;
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DbSegment {
    pub db: u64,
    pub start: u64,
    pub end: u64,
    pub keys: u64,
    pub expires: u64,
}

pub struct ResolveOutcome {
    pub segments: Vec<DbSegment>,
    pub identical_duplicates: u64,
    pub resolved_conflicts: u64,
}

fn io_error(error: io::Error) -> String {
    format!("Cannot process merge temporary data: {error}")
}

fn same_key(left: &SortEntry, right: &SortEntry) -> bool {
    left.db == right.db && left.key == right.key
}

fn read_record(file: &mut File, entry: &SortEntry, buffer: &mut Vec<u8>) -> Result<(), String> {
    let len = usize::try_from(entry.len)
        .map_err(|_| format!("Record length {} is too large", entry.len))?;
    buffer.clear();
    buffer.resize(len, 0);
    file.seek(SeekFrom::Start(entry.offset)).map_err(io_error)?;
    file.read_exact(buffer).map_err(io_error)?;
    Ok(())
}

fn source_label(sources: &[PathBuf], index: u64) -> String {
    usize::try_from(index)
        .ok()
        .and_then(|index| sources.get(index))
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| format!("source #{index}"))
}

fn format_key(key: &[u8]) -> String {
    match std::str::from_utf8(key) {
        Ok(text) => format!("'{}'", text.escape_default()),
        Err(_) => format!("0x{}", hex::encode(key)),
    }
}

pub fn resolve(
    run_paths: &[PathBuf],
    payload_path: &Path,
    resolved_path: &Path,
    source_paths: &[PathBuf],
    policy: RdbMergeConflict,
) -> Result<ResolveOutcome, String> {
    let mut stream = MergedRuns::open(run_paths).map_err(io_error)?;
    let mut payload = File::open(payload_path).map_err(io_error)?;
    let mut writer = BufWriter::new(File::create(resolved_path).map_err(io_error)?);

    let mut segments = Vec::new();
    let mut current_db: Option<u64> = None;
    let mut current_start = 0u64;
    let mut current_keys = 0u64;
    let mut current_expires = 0u64;
    let mut resolved_len = 0u64;
    let mut identical_duplicates = 0u64;
    let mut resolved_conflicts = 0u64;

    let mut next_entry = stream.next_entry().map_err(io_error)?;
    while let Some(first) = next_entry.take() {
        let mut base_raw = Vec::new();
        read_record(&mut payload, &first, &mut base_raw)?;
        let mut last_entry = first.clone();
        let mut differing: Option<SortEntry> = None;
        let mut probe_raw = Vec::new();
        let mut group_len = 1u64;

        loop {
            match stream.next_entry().map_err(io_error)? {
                Some(entry) if same_key(&first, &entry) => {
                    group_len = group_len.saturating_add(1);
                    read_record(&mut payload, &entry, &mut probe_raw)?;
                    if probe_raw != base_raw && differing.is_none() {
                        differing = Some(entry.clone());
                    }
                    last_entry = entry;
                }
                Some(entry) => {
                    next_entry = Some(entry);
                    break;
                }
                None => break,
            }
        }

        let conflict = differing.is_some();
        if let Some(other) = &differing {
            if policy == RdbMergeConflict::Error {
                return Err(format!(
                    "Conflicting records for db {} key {}: {} at offset {} and {} at offset {}",
                    first.db,
                    format_key(&first.key),
                    source_label(source_paths, first.source),
                    first.offset,
                    source_label(source_paths, other.source),
                    other.offset,
                ));
            }
            resolved_conflicts = resolved_conflicts.saturating_add(1);
        } else {
            identical_duplicates = identical_duplicates.saturating_add(group_len - 1);
        }

        let choose_last = conflict && policy == RdbMergeConflict::Last;
        if choose_last {
            read_record(&mut payload, &last_entry, &mut probe_raw)?;
        }
        let chosen_entry = if choose_last { &last_entry } else { &first };
        let chosen_raw: &[u8] = if choose_last { &probe_raw } else { &base_raw };

        if current_db != Some(chosen_entry.db) {
            if let Some(db) = current_db {
                segments.push(DbSegment {
                    db,
                    start: current_start,
                    end: resolved_len,
                    keys: current_keys,
                    expires: current_expires,
                });
            }
            current_db = Some(chosen_entry.db);
            current_start = resolved_len;
            current_keys = 0;
            current_expires = 0;
        }
        writer.write_all(chosen_raw).map_err(io_error)?;
        resolved_len = resolved_len.saturating_add(chosen_entry.len);
        current_keys = current_keys.saturating_add(1);
        if chosen_entry.expires {
            current_expires = current_expires.saturating_add(1);
        }
    }

    if let Some(db) = current_db {
        segments.push(DbSegment {
            db,
            start: current_start,
            end: resolved_len,
            keys: current_keys,
            expires: current_expires,
        });
    }
    writer.flush().map_err(io_error)?;
    Ok(ResolveOutcome {
        segments,
        identical_duplicates,
        resolved_conflicts,
    })
}

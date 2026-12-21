use super::spool::{MergedRuns, SortEntry, SortRuns};
use super::*;
use crate::check::visit_rdb_events_at;
use crate::cli::RdbMergeConflict;
use crate::record::ScanEvent;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use versal::foundation::io::persistence::rdb::compression::encode_rdb_stream;
use versal::foundation::io::persistence::{
    crc64, save_len, save_string, RDB_OPCODE_AUX, RDB_OPCODE_EOF, RDB_OPCODE_EXPIRETIME_MS,
    RDB_OPCODE_SELECTDB,
};
use versal::key_hash_slot;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should follow the Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "versal-rdb-merge-test-{}-{}-{}",
            std::process::id(),
            nonce,
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).expect("merge test directory should be creatable");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct RecordSpec {
    db: u64,
    key: Vec<u8>,
    value: Vec<u8>,
    expire: Option<i64>,
}

fn record(db: u64, key: &[u8], value: &[u8]) -> RecordSpec {
    RecordSpec {
        db,
        key: key.to_vec(),
        value: value.to_vec(),
        expire: None,
    }
}

fn build_rdb(records: &[RecordSpec]) -> Vec<u8> {
    let mut data = b"VALKEY081".to_vec();
    data.push(RDB_OPCODE_AUX);
    save_string(&mut data, b"used-mem");
    save_string(&mut data, b"999");
    let mut current_db = None;
    for record in records {
        if current_db != Some(record.db) {
            data.push(RDB_OPCODE_SELECTDB);
            save_len(&mut data, record.db);
            current_db = Some(record.db);
        }
        if let Some(expire) = record.expire {
            data.push(RDB_OPCODE_EXPIRETIME_MS);
            data.extend_from_slice(&expire.to_le_bytes());
        }
        data.push(0);
        save_string(&mut data, &record.key);
        save_string(&mut data, &record.value);
    }
    data.push(RDB_OPCODE_EOF);
    let checksum = crc64(0, &data);
    data.extend_from_slice(&checksum.to_le_bytes());
    data
}

#[derive(Debug, Eq, PartialEq)]
struct InspectedRecord {
    db: u64,
    key: Vec<u8>,
    value: Vec<u8>,
    expire_at_ms: Option<i64>,
    raw: Vec<u8>,
}

struct Inspection {
    records: Vec<InspectedRecord>,
    aux_keys: Vec<Vec<u8>>,
    rdbver: u64,
}

fn inspect_rdb(path: &Path) -> Inspection {
    let data = fs::read(path).expect("RDB should be readable");
    let mut records = Vec::new();
    let mut aux_keys = Vec::new();
    let report = visit_rdb_events_at(&data, 0, &mut |event| {
        match event {
            ScanEvent::Record(record) => records.push(InspectedRecord {
                db: record.db,
                key: record.key.to_vec(),
                value: record.value.as_bytes().to_vec(),
                expire_at_ms: record.expire_at_ms,
                raw: record.raw.to_vec(),
            }),
            ScanEvent::Aux { key, .. } => aux_keys.push(key.to_vec()),
            _ => {}
        }
        Ok(())
    })
    .expect("merged RDB should be valid");
    Inspection {
        records,
        aux_keys,
        rdbver: report.state.rdbver,
    }
}

fn options(
    output: &Path,
    slots: &str,
    sources: &[&Path],
    on_conflict: RdbMergeConflict,
) -> RdbMergeOptions {
    RdbMergeOptions {
        output: output.to_path_buf(),
        slots: slots.to_string(),
        sources: sources.iter().map(|path| path.to_path_buf()).collect(),
        on_conflict,
    }
}

fn key_outside_range(start: u16, end: u16, prefix: &str) -> Vec<u8> {
    for index in 0..100_000u32 {
        let key = format!("{prefix}{index}").into_bytes();
        let slot = key_hash_slot(&key);
        if slot < start || slot > end {
            return key;
        }
    }
    panic!("could not find a key outside slot range {start}-{end}");
}

fn find_spanning_range(first: &[u8], second: &[u8]) -> (u16, u16) {
    let left = key_hash_slot(first);
    let right = key_hash_slot(second);
    (left.min(right), left.max(right))
}

#[test]
fn parses_comma_separated_slot_ranges_and_rejects_invalid_values() {
    let set = SlotSet::parse("0-2,5,16383-16383").unwrap();
    for slot in [0, 1, 2, 5, 16_383] {
        assert!(set.contains(slot), "slot {slot}");
    }
    for slot in [3, 4, 6, 16_382] {
        assert!(!set.contains(slot), "slot {slot}");
    }

    for invalid in [
        "",
        " ",
        "1,",
        ",1",
        "1-2-3",
        "-1",
        "1-",
        "-",
        "16384",
        "0-16384",
        "2-1",
        "18446744073709551616",
        "1-18446744073709551616",
    ] {
        assert!(SlotSet::parse(invalid).is_err(), "{invalid:?}");
    }
}

#[test]
fn merges_shared_slot_ranges_across_sources_and_preserves_raw_records() {
    let directory = TempDir::new();
    let first = b"alpha";
    let second = b"beta";
    let (start, end) = find_spanning_range(first, second);
    let skipped = key_outside_range(start, end, "outside");
    let first_source = directory.path().join("first.rdb");
    let second_source = directory.path().join("second.rdb");
    let output = directory.path().join("merged.rdb");

    let mut record_one = record(0, first, b"one");
    record_one.expire = Some(4_102_444_800_000);
    let record_two = record(1, second, b"two");
    fs::write(
        &first_source,
        build_rdb(&[record_one.clone(), record(0, &skipped, b"drop-one")]),
    )
    .unwrap();
    fs::write(
        &second_source,
        build_rdb(&[record_two.clone(), record(1, &skipped, b"drop-two")]),
    )
    .unwrap();
    let first_source_raw = fs::read(&first_source).unwrap();
    let first_inspection = inspect_rdb(&first_source);
    let source_raw = first_inspection
        .records
        .iter()
        .find(|record| record.key == first)
        .unwrap()
        .raw
        .clone();

    let summary = execute(&options(
        &output,
        &format!("{start}-{end}"),
        &[&first_source, &second_source],
        RdbMergeConflict::Error,
    ))
    .unwrap();

    assert_eq!(summary.sources.len(), 2);
    assert_eq!(summary.selected_records, 2);
    assert_eq!(summary.output_records, 2);
    assert_eq!(summary.identical_duplicates, 0);
    assert_eq!(summary.resolved_conflicts, 0);
    assert_eq!(summary.output_bytes, fs::metadata(&output).unwrap().len());
    assert_eq!(
        summary.databases,
        vec![
            DatabaseSummary {
                db: 0,
                keys: 1,
                expires: 1,
            },
            DatabaseSummary {
                db: 1,
                keys: 1,
                expires: 0,
            },
        ]
    );

    let inspection = inspect_rdb(&output);
    assert_eq!(
        inspection.rdbver,
        versal::foundation::io::persistence::codec::types::RDB_VERSION as u64
    );
    assert_eq!(inspection.records.len(), 2);
    assert_eq!(inspection.records[0].db, 0);
    assert_eq!(inspection.records[0].key, first);
    assert_eq!(inspection.records[0].value, b"one");
    assert_eq!(inspection.records[0].expire_at_ms, Some(4_102_444_800_000));
    assert_eq!(inspection.records[0].raw, source_raw);
    assert_eq!(inspection.records[1].db, 1);
    assert_eq!(inspection.records[1].key, second);
    assert_eq!(inspection.records[1].value, b"two");
    assert_eq!(inspection.records[1].expire_at_ms, None);
    assert!(inspection.aux_keys.iter().any(|key| key == b"valkey-ver"));
    assert!(inspection.aux_keys.iter().all(|key| key != b"used-mem"));
    assert!(!first_source_raw.is_empty());
    assert_eq!(fs::read(&first_source).unwrap(), first_source_raw);

    let mut dbs = versal::foundation::io::store::kv_engine::DbSet::new(16);
    let (loaded, _) = versal::foundation::io::persistence::load_rdb_bytes_checked(
        &fs::read(&output).unwrap(),
        &mut dbs,
        true,
    )
    .expect("merged RDB should load through the server loader");
    assert_eq!(loaded, 2);
    assert_eq!(
        dbs.get(0).unwrap().get_no_expire(first).unwrap().as_bytes(),
        b"one"
    );
    assert_eq!(
        dbs.get(1)
            .unwrap()
            .get_no_expire(second)
            .unwrap()
            .as_bytes(),
        b"two"
    );
}

#[test]
fn conflict_policy_rejects_ambiguous_keys_and_can_select_first_or_last() {
    let directory = TempDir::new();
    let slot = key_hash_slot(b"shared");
    let first_source = directory.path().join("first.rdb");
    let second_source = directory.path().join("second.rdb");
    fs::write(&first_source, build_rdb(&[record(0, b"shared", b"first")])).unwrap();
    fs::write(&second_source, build_rdb(&[record(0, b"shared", b"last")])).unwrap();
    let slots = slot.to_string();

    let rejected = directory.path().join("rejected.rdb");
    let error = execute(&options(
        &rejected,
        &slots,
        &[&first_source, &second_source],
        RdbMergeConflict::Error,
    ))
    .unwrap_err();
    assert!(error.contains("Conflicting records for db 0 key 'shared'"));
    assert!(error.contains("first.rdb"));
    assert!(error.contains("second.rdb"));
    assert!(!rejected.exists());

    let selected_first = directory.path().join("first-wins.rdb");
    let summary = execute(&options(
        &selected_first,
        &slots,
        &[&first_source, &second_source],
        RdbMergeConflict::First,
    ))
    .unwrap();
    assert_eq!(summary.resolved_conflicts, 1);
    assert_eq!(summary.identical_duplicates, 0);
    assert_eq!(inspect_rdb(&selected_first).records[0].value, b"first");

    let selected_last = directory.path().join("last-wins.rdb");
    let summary = execute(&options(
        &selected_last,
        &slots,
        &[&first_source, &second_source],
        RdbMergeConflict::Last,
    ))
    .unwrap();
    assert_eq!(summary.resolved_conflicts, 1);
    assert_eq!(inspect_rdb(&selected_last).records[0].value, b"last");
}

#[test]
fn identical_records_across_sources_are_collapsed() {
    let directory = TempDir::new();
    let slot = key_hash_slot(b"same");
    let first_source = directory.path().join("first.rdb");
    let second_source = directory.path().join("second.rdb");
    let mut stored = record(0, b"same", b"value");
    stored.expire = Some(1_900_000_000_000);
    let bytes = build_rdb(&[stored]);
    fs::write(&first_source, &bytes).unwrap();
    fs::write(&second_source, &bytes).unwrap();
    let output = directory.path().join("merged.rdb");

    let summary = execute(&options(
        &output,
        &slot.to_string(),
        &[&first_source, &second_source],
        RdbMergeConflict::Error,
    ))
    .unwrap();
    assert_eq!(summary.selected_records, 2);
    assert_eq!(summary.output_records, 1);
    assert_eq!(summary.identical_duplicates, 1);
    assert_eq!(summary.resolved_conflicts, 0);
    let inspection = inspect_rdb(&output);
    assert_eq!(inspection.records.len(), 1);
    assert_eq!(inspection.records[0].value, b"value");
    assert_eq!(inspection.records[0].expire_at_ms, Some(1_900_000_000_000));
}

#[test]
fn hash_tags_share_the_same_slot_and_empty_results_are_valid() {
    let directory = TempDir::new();
    let source = directory.path().join("source.rdb");
    let output = directory.path().join("merged.rdb");
    fs::write(
        &source,
        build_rdb(&[record(0, b"{shared}a", b"1"), record(0, b"{shared}b", b"2")]),
    )
    .unwrap();
    let slot = key_hash_slot(b"{shared}a");
    assert_eq!(slot, key_hash_slot(b"{shared}b"));
    let summary = execute(&options(
        &output,
        &slot.to_string(),
        &[&source],
        RdbMergeConflict::Error,
    ))
    .unwrap();
    assert_eq!(summary.output_records, 2);
    assert_eq!(inspect_rdb(&output).records.len(), 2);

    let empty_source = directory.path().join("empty-source.rdb");
    fs::write(&empty_source, build_rdb(&[record(0, b"other", b"v")])).unwrap();
    let empty_output = directory.path().join("empty.rdb");
    let other_slot = key_hash_slot(b"not-present");
    let summary = execute(&options(
        &empty_output,
        &other_slot.to_string(),
        &[&empty_source],
        RdbMergeConflict::Error,
    ))
    .unwrap();
    assert_eq!(summary.output_records, 0);
    let inspection = inspect_rdb(&empty_output);
    assert!(inspection.records.is_empty());
    assert!(inspection.aux_keys.iter().any(|key| key == b"valkey-ver"));
}

#[test]
fn decodes_streaming_compressed_inputs_and_writes_a_plain_rdb() {
    let directory = TempDir::new();
    let slot = key_hash_slot(b"compressed");
    let source = directory.path().join("compressed.rdb");
    let output = directory.path().join("merged.rdb");
    let logical = build_rdb(&[record(0, b"compressed", b"value")]);
    fs::write(&source, encode_rdb_stream(&logical, true).unwrap()).unwrap();

    let summary = execute(&options(
        &output,
        &slot.to_string(),
        &[&source],
        RdbMergeConflict::Error,
    ))
    .unwrap();
    assert_eq!(summary.output_records, 1);
    let inspection = inspect_rdb(&output);
    assert_eq!(inspection.records[0].value, b"value");
    assert_eq!(
        inspection.records[0].raw,
        inspect_rdb(&source).records[0].raw
    );
}

#[test]
fn rejects_unsupported_global_records_corruption_and_foreign_versions() {
    let directory = TempDir::new();
    let slots = key_hash_slot(b"k").to_string();

    let function_source = directory.path().join("function.rdb");
    let mut function_rdb = b"VALKEY081".to_vec();
    function_rdb.push(245);
    save_string(&mut function_rdb, b"function-library");
    function_rdb.push(255);
    let checksum = crc64(0, &function_rdb);
    function_rdb.extend_from_slice(&checksum.to_le_bytes());
    fs::write(&function_source, function_rdb).unwrap();
    let output = directory.path().join("rejected.rdb");
    let error = execute(&options(
        &output,
        &slots,
        &[&function_source],
        RdbMergeConflict::Error,
    ))
    .unwrap_err();
    assert!(error.contains("FUNCTION libraries cannot be merged"));
    assert!(!output.exists());

    let slot_import_source = directory.path().join("slot-import.rdb");
    let mut slot_import_rdb = b"VALKEY080".to_vec();
    slot_import_rdb.push(243);
    save_string(&mut slot_import_rdb, &[b'a'; 40]);
    save_len(&mut slot_import_rdb, 1);
    save_len(&mut slot_import_rdb, 0);
    save_len(&mut slot_import_rdb, 10);
    slot_import_rdb.push(RDB_OPCODE_EOF);
    let checksum = crc64(0, &slot_import_rdb);
    slot_import_rdb.extend_from_slice(&checksum.to_le_bytes());
    fs::write(&slot_import_source, slot_import_rdb).unwrap();
    let error = execute(&options(
        &output,
        &slots,
        &[&slot_import_source],
        RdbMergeConflict::Error,
    ))
    .unwrap_err();
    assert!(error.contains("SLOT_IMPORT records cannot be merged"));
    assert!(!output.exists());

    let module_source = directory.path().join("module-aux.rdb");
    let mut module_rdb = b"VALKEY081".to_vec();
    module_rdb.push(247);
    save_len(&mut module_rdb, 0);
    save_len(&mut module_rdb, 0);
    save_len(&mut module_rdb, 0);
    save_string(&mut module_rdb, b"module-payload");
    module_rdb.push(RDB_OPCODE_EOF);
    let checksum = crc64(0, &module_rdb);
    module_rdb.extend_from_slice(&checksum.to_le_bytes());
    fs::write(&module_source, module_rdb).unwrap();
    let error = execute(&options(
        &output,
        &slots,
        &[&module_source],
        RdbMergeConflict::Error,
    ))
    .unwrap_err();
    assert!(error.contains("MODULE AUX records cannot be merged"));
    assert!(!output.exists());

    let corrupt_source = directory.path().join("corrupt.rdb");
    let mut corrupt = build_rdb(&[record(0, b"k", b"v")]);
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0x80;
    fs::write(&corrupt_source, corrupt).unwrap();
    let error = execute(&options(
        &output,
        &slots,
        &[&corrupt_source],
        RdbMergeConflict::Error,
    ))
    .unwrap_err();
    assert!(error.contains("CRC"));
    assert!(!output.exists());

    let foreign_source = directory.path().join("foreign.rdb");
    let mut foreign = b"REDIS0012".to_vec();
    foreign.push(255);
    foreign.extend_from_slice(&0u64.to_le_bytes());
    fs::write(&foreign_source, foreign).unwrap();
    let error = execute(&options(
        &output,
        &slots,
        &[&foreign_source],
        RdbMergeConflict::Error,
    ))
    .unwrap_err();
    assert!(error.contains("Unsupported RDB version 12"));
    assert!(!output.exists());
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 5);
}

#[test]
fn refuses_to_overwrite_existing_output_or_the_source_file() {
    let directory = TempDir::new();
    let source = directory.path().join("source.rdb");
    let source_bytes = build_rdb(&[record(0, b"k", b"v")]);
    fs::write(&source, &source_bytes).unwrap();
    let slots = key_hash_slot(b"k").to_string();

    let same_path_error = execute(&options(
        &source,
        &slots,
        &[&source],
        RdbMergeConflict::Error,
    ))
    .unwrap_err();
    assert!(same_path_error.contains("must differ"));
    assert_eq!(fs::read(&source).unwrap(), source_bytes);

    let existing = directory.path().join("existing.rdb");
    fs::write(&existing, b"keep").unwrap();
    let error = execute(&options(
        &existing,
        &slots,
        &[&source],
        RdbMergeConflict::Error,
    ))
    .unwrap_err();
    assert!(error.contains("already exists"));
    assert_eq!(fs::read(&existing).unwrap(), b"keep");
}

#[test]
fn external_sort_merges_multiple_runs_in_order() {
    let directory = TempDir::new();
    let mut runs = SortRuns::with_limit(directory.path().to_path_buf(), 1);
    for index in 0..80u64 {
        let key = format!("key-{:03}", 80 - index).into_bytes();
        runs.push(SortEntry {
            db: index % 3,
            key,
            source: index % 2,
            sequence: index,
            offset: index * 10,
            len: 10,
            expires: index % 3 == 0,
        })
        .unwrap();
    }
    let paths = runs.finish().unwrap();
    assert!(paths.len() > 1);
    let mut merged = MergedRuns::open(&paths).unwrap();
    let mut entries = Vec::new();
    while let Some(entry) = merged.next_entry().unwrap() {
        entries.push(entry);
    }
    assert_eq!(entries.len(), 80);
    let mut sorted = entries.clone();
    sorted.sort();
    assert_eq!(entries, sorted);
}

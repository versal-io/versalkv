use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_SORT_MEMORY_LIMIT: usize = 8 * 1024 * 1024;
const MAX_OPEN_RUNS: usize = 32;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

fn next_temp_id() -> u64 {
    NEXT_TEMP_ID.fetch_add(1, AtomicOrdering::Relaxed)
}

pub fn unique_temp_path(dir: &Path, prefix: &str) -> PathBuf {
    dir.join(format!("{prefix}-{}.tmp", next_temp_id()))
}

pub struct TempWorkspace {
    dir: PathBuf,
}

impl TempWorkspace {
    pub fn create_near(target: &Path) -> io::Result<Self> {
        let parent = target
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let pid = std::process::id();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        for _ in 0..32 {
            let id = next_temp_id();
            let dir = parent.join(format!(".versal-rdb-merge-{pid}-{nonce}-{id}.tmp"));
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(Self { dir }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Cannot allocate a temporary merge directory",
        ))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub struct PayloadSpool {
    writer: BufWriter<File>,
    len: u64,
}

impl PayloadSpool {
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = File::create(path)?;
        Ok(Self {
            writer: BufWriter::new(file),
            len: 0,
        })
    }

    pub fn append(&mut self, raw: &[u8]) -> io::Result<(u64, u64)> {
        let offset = self.len;
        self.writer.write_all(raw)?;
        let length = raw.len() as u64;
        self.len = self.len.saturating_add(length);
        Ok((offset, length))
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SortEntry {
    pub db: u64,
    pub key: Vec<u8>,
    pub source: u64,
    pub sequence: u64,
    pub offset: u64,
    pub len: u64,
    pub expires: bool,
}

impl SortEntry {
    fn memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.key.capacity())
    }
}

impl Ord for SortEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.db
            .cmp(&other.db)
            .then_with(|| self.key.cmp(&other.key))
            .then_with(|| self.source.cmp(&other.source))
            .then_with(|| self.sequence.cmp(&other.sequence))
    }
}

impl PartialOrd for SortEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub struct SortRuns {
    dir: PathBuf,
    entries: Vec<SortEntry>,
    memory_used: usize,
    memory_limit: usize,
    runs: Vec<PathBuf>,
}

impl SortRuns {
    pub fn new(dir: PathBuf) -> Self {
        Self::with_limit(dir, DEFAULT_SORT_MEMORY_LIMIT)
    }

    pub fn with_limit(dir: PathBuf, memory_limit: usize) -> Self {
        Self {
            dir,
            entries: Vec::new(),
            memory_used: 0,
            memory_limit: memory_limit.max(1),
            runs: Vec::new(),
        }
    }

    pub fn push(&mut self, entry: SortEntry) -> io::Result<()> {
        self.memory_used = self.memory_used.saturating_add(entry.memory_bytes());
        self.entries.push(entry);
        if self.memory_used >= self.memory_limit {
            self.flush_run()?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<Vec<PathBuf>> {
        self.flush_run()?;
        reduce_runs(&self.dir, self.runs)
    }

    fn flush_run(&mut self) -> io::Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        self.entries.sort_unstable();
        let path = unique_temp_path(&self.dir, "run");
        let mut writer = BufWriter::new(File::create(&path)?);
        for entry in &self.entries {
            write_entry(&mut writer, entry)?;
        }
        writer.flush()?;
        self.entries = Vec::new();
        self.memory_used = 0;
        self.runs.push(path);
        Ok(())
    }
}

fn reduce_runs(dir: &Path, mut runs: Vec<PathBuf>) -> io::Result<Vec<PathBuf>> {
    while runs.len() > MAX_OPEN_RUNS {
        let mut next = Vec::with_capacity(runs.len().div_ceil(MAX_OPEN_RUNS));
        for chunk in runs.chunks(MAX_OPEN_RUNS) {
            if chunk.len() == 1 {
                next.push(chunk[0].clone());
                continue;
            }
            let path = unique_temp_path(dir, "run-merge");
            let mut merged = MergedRuns::open(chunk)?;
            let mut writer = BufWriter::new(File::create(&path)?);
            while let Some(entry) = merged.next_entry()? {
                write_entry(&mut writer, &entry)?;
            }
            writer.flush()?;
            next.push(path);
        }
        runs = next;
    }
    Ok(runs)
}

fn write_entry(writer: &mut impl Write, entry: &SortEntry) -> io::Result<()> {
    writer.write_all(&entry.db.to_le_bytes())?;
    writer.write_all(&(entry.key.len() as u64).to_le_bytes())?;
    writer.write_all(&entry.key)?;
    writer.write_all(&entry.source.to_le_bytes())?;
    writer.write_all(&entry.sequence.to_le_bytes())?;
    writer.write_all(&entry.offset.to_le_bytes())?;
    writer.write_all(&entry.len.to_le_bytes())?;
    writer.write_all(&[u8::from(entry.expires)])?;
    Ok(())
}

fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_entry(reader: &mut impl Read) -> io::Result<Option<SortEntry>> {
    let mut first = [0u8; 1];
    if reader.read(&mut first)? == 0 {
        return Ok(None);
    }
    let mut db_bytes = [0u8; 8];
    db_bytes[0] = first[0];
    reader.read_exact(&mut db_bytes[1..])?;
    let db = u64::from_le_bytes(db_bytes);
    let key_len = read_u64(reader)?;
    let key_len = usize::try_from(key_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "run key length overflow"))?;
    let mut key = vec![0u8; key_len];
    reader.read_exact(&mut key)?;
    let source = read_u64(reader)?;
    let sequence = read_u64(reader)?;
    let offset = read_u64(reader)?;
    let len = read_u64(reader)?;
    let mut expires = [0u8; 1];
    reader.read_exact(&mut expires)?;
    Ok(Some(SortEntry {
        db,
        key,
        source,
        sequence,
        offset,
        len,
        expires: expires[0] != 0,
    }))
}

struct HeapEntry {
    entry: SortEntry,
    run: usize,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .entry
            .cmp(&self.entry)
            .then_with(|| other.run.cmp(&self.run))
    }
}

pub struct MergedRuns {
    readers: Vec<BufReader<File>>,
    heap: BinaryHeap<HeapEntry>,
}

impl MergedRuns {
    pub fn open(paths: &[PathBuf]) -> io::Result<Self> {
        let mut readers = Vec::with_capacity(paths.len());
        let mut heap = BinaryHeap::new();
        for (run, path) in paths.iter().enumerate() {
            let mut reader = BufReader::new(File::open(path)?);
            if let Some(entry) = read_entry(&mut reader)? {
                heap.push(HeapEntry { entry, run });
            }
            readers.push(reader);
        }
        Ok(Self { readers, heap })
    }

    pub fn next_entry(&mut self) -> io::Result<Option<SortEntry>> {
        let Some(item) = self.heap.pop() else {
            return Ok(None);
        };
        if let Some(entry) = read_entry(&mut self.readers[item.run])? {
            self.heap.push(HeapEntry {
                entry,
                run: item.run,
            });
        }
        Ok(Some(item.entry))
    }
}

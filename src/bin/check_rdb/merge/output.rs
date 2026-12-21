use super::resolve::DbSegment;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use versal::foundation::io::persistence::codec::types::RDB_VERSION;
use versal::foundation::io::persistence::{
    crc64, save_len, save_string, RDB_OPCODE_AUX, RDB_OPCODE_EOF, RDB_OPCODE_RESIZEDB,
    RDB_OPCODE_SELECTDB,
};
use versal::foundation::memory::util_version::REDIS_VERSION;

const OUTPUT_BUFFER_BYTES: usize = 64 * 1024;

struct RdbOutput {
    file: File,
    buffer: Vec<u8>,
    crc: u64,
    bytes: u64,
}

impl RdbOutput {
    fn new(file: File) -> Self {
        Self {
            file,
            buffer: Vec::with_capacity(OUTPUT_BUFFER_BYTES),
            crc: 0,
            bytes: 0,
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.crc = crc64(self.crc, bytes);
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        if self.buffer.len().saturating_add(bytes.len()) > OUTPUT_BUFFER_BYTES {
            self.flush_buffer()?;
            if bytes.len() >= OUTPUT_BUFFER_BYTES {
                return self.file.write_all(bytes);
            }
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    fn flush_buffer(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            self.file.write_all(&self.buffer)?;
            self.buffer.clear();
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<u64> {
        self.flush_buffer()?;
        let checksum = self.crc;
        self.file.write_all(&checksum.to_le_bytes())?;
        self.bytes = self.bytes.saturating_add(8);
        self.file.sync_all()?;
        Ok(self.bytes)
    }
}

fn io_error(error: io::Error) -> String {
    format!("Cannot write merged RDB: {error}")
}

fn write_aux(writer: &mut RdbOutput, key: &[u8], value: &[u8]) -> Result<(), String> {
    let mut payload = Vec::with_capacity(1 + key.len() + value.len() + 8);
    payload.push(RDB_OPCODE_AUX);
    save_string(&mut payload, key);
    save_string(&mut payload, value);
    writer.write_bytes(&payload).map_err(io_error)
}

fn write_selectdb(writer: &mut RdbOutput, db: u64) -> Result<(), String> {
    let mut payload = vec![RDB_OPCODE_SELECTDB];
    save_len(&mut payload, db);
    writer.write_bytes(&payload).map_err(io_error)
}

fn write_resizedb(writer: &mut RdbOutput, keys: u64, expires: u64) -> Result<(), String> {
    let mut payload = vec![RDB_OPCODE_RESIZEDB];
    save_len(&mut payload, keys);
    save_len(&mut payload, expires);
    writer.write_bytes(&payload).map_err(io_error)
}

pub fn compose(
    output_path: &Path,
    resolved_path: &Path,
    segments: &[DbSegment],
    created_at_secs: u64,
) -> Result<u64, String> {
    let file = File::create(output_path).map_err(io_error)?;
    let mut writer = RdbOutput::new(file);
    writer
        .write_bytes(format!("VALKEY{:03}", RDB_VERSION).as_bytes())
        .map_err(io_error)?;
    write_aux(&mut writer, b"valkey-ver", REDIS_VERSION.as_bytes())?;
    write_aux(&mut writer, b"redis-bits", b"64")?;
    write_aux(
        &mut writer,
        b"ctime",
        created_at_secs.to_string().as_bytes(),
    )?;

    let mut source = BufReader::new(File::open(resolved_path).map_err(io_error)?);
    let mut copy_buffer = vec![0u8; OUTPUT_BUFFER_BYTES];
    for segment in segments {
        write_selectdb(&mut writer, segment.db)?;
        write_resizedb(&mut writer, segment.keys, segment.expires)?;
        let mut remaining = segment
            .end
            .checked_sub(segment.start)
            .ok_or_else(|| "Invalid resolved database segment".to_string())?;
        while remaining > 0 {
            let chunk = remaining.min(copy_buffer.len() as u64) as usize;
            source
                .read_exact(&mut copy_buffer[..chunk])
                .map_err(io_error)?;
            writer
                .write_bytes(&copy_buffer[..chunk])
                .map_err(io_error)?;
            remaining -= chunk as u64;
        }
    }
    writer.write_bytes(&[RDB_OPCODE_EOF]).map_err(io_error)?;
    writer.finish().map_err(io_error)
}

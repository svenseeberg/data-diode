mod clock;
mod ntp;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use log::{error, info, warn};
use sha2::{Digest, Sha256};

use diode_common::auth::{PacketAuth, SEAL_OVERHEAD, is_sealed, load_auth};
use diode_common::hash::md5_hex;
use diode_common::logging::init_logger;
use diode_common::proto::{
    BATCH_DATA_CHUNKS, BATCH_PARITY_CHUNKS, CHUNK_SIZE, HEADER_SIZE, PKG_TYPE_DATA, PKG_TYPE_END,
    PKG_TYPE_PARITY, PKG_TYPE_START, PKG_TYPE_UDP, SHARD_SIZE, UDP_MAX_FORWARD_BYTES,
    decode_parity_field, decode_time_fields, is_safe_rel_path, is_time_packet,
};

/// Strip non-printable and C0/C1 control bytes before a string originating
/// from a remote START payload is interpolated into a `log::!` macro (which
/// feeds both stdout and syslog). Keeps only ASCII graphic characters plus
/// space and horizontal tab, so newline/carriage-return injection into log
/// framing is suppressed.
///
/// Note: `:` is an ASCII graphic character and is *not* filtered — a remote
/// payload can still begin with `:`. In classic syslog the severity marker is
/// `LOG_TAG.severity` (a decimal *number*, not `:`), so a leading `:` is not
/// a severity-injection vector in practice; the filter's purpose is
/// controlling log framing, not sanitizing syslog fields.
fn log_safe(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_graphic() || matches!(c, ' ' | '\t'))
        .collect()
}

/// Safety cap on memory held for the current batch. Normal operation uses
/// far less (~1 MB per batch); this only fires if something is wrong.
const BUFFER_BYTE_LIMIT: usize = 8 * 1024 * 1024;

/// Largest datagram accepted off the wire. Legitimate packets are at most
/// `HEADER_SIZE + SHARD_SIZE + SEAL_OVERHEAD` bytes (START carries a path instead,
/// which has to fit in one unfragmented datagram anyway). Anything bigger is
/// dropped before it is queued, which also bounds the memory per queue slot.
const MAX_WIRE_PACKET: usize = 2048;

/// Packets queued between the socket thread and the worker. When the worker
/// falls behind, further packets are dropped (and recovered by FEC like any
/// other loss) instead of growing the queue without limit.
const PACKET_QUEUE_LEN: usize = 16 * 1024;

/// Reassembly fragments queued for the UDP forwarder thread.
const UDP_QUEUE_LEN: usize = 1024;

/// Minimum time between two "packets dropped" log lines.
const DROP_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Counts packets the socket thread refused and reports them at most once
/// per [`DROP_LOG_INTERVAL`], so a flood cannot also flood the log.
struct DropLog {
    bad_tag: u64,
    no_key: u64,
    oversize: u64,
    queue_full: u64,
    last_report: Option<Instant>,
}

impl DropLog {
    fn new() -> Self {
        Self {
            bad_tag: 0,
            no_key: 0,
            oversize: 0,
            queue_full: 0,
            last_report: None,
        }
    }

    fn report(&mut self) {
        if self.bad_tag + self.no_key + self.oversize + self.queue_full == 0 {
            return;
        }
        if self.last_report.is_some_and(|t| t.elapsed() < DROP_LOG_INTERVAL) {
            return;
        }
        warn!(
            "Dropped packets: {} failed authentication, {} encrypted but no --key-file \
             set here, {} oversized, {} queue full",
            self.bad_tag, self.no_key, self.oversize, self.queue_full
        );
        self.bad_tag = 0;
        self.no_key = 0;
        self.oversize = 0;
        self.queue_full = 0;
        self.last_report = Some(Instant::now());
    }
}

#[derive(Parser, Debug, Clone)]
#[command(about = "Receive files through unidirectional serial device")]
struct Args {
    #[arg(long, default_value = "10.125.125.255", help = "Bind to broadcast address / subnet")]
    bind_subnet: String,

    #[arg(long, default_value_t = 5005, help = "Bind port")]
    bind_port: u16,

    #[arg(long, help = "directory to which received files are written")]
    directory: String,

    #[arg(long, help = "serial device, i.e. /dev/cuaU1")]
    arduino: Option<String>,

    #[arg(long, help = "Target port for UDP packet forwarding.")]
    udp_target_port: Option<u16>,

    #[arg(long, default_value = "127.0.0.1", help = "Target ip for UDP packet forwarding.")]
    udp_target_ip: String,

    #[arg(
        long,
        default_value_t = 8 * 1024 * 1024,
        help = "Requested SO_RCVBUF size in bytes (best-effort, capped by kernel)"
    )]
    rcvbuf: i32,

    #[arg(
        long,
        help = "File with the pre-shared key. When set, packets are decrypted and those without a valid HMAC are dropped."
    )]
    key_file: Option<PathBuf>,

    #[arg(
        long,
        requires = "user",
        help = "Set this host's clock from the time beacons of diode_send --send-time. Start as root together with --user."
    )]
    set_clock: bool,

    #[arg(
        long,
        help = "Answer NTP requests on this address (e.g. 127.0.0.1:123) with the time from the beacons of diode_send --send-time, for a local ntpd to sync to. Port 123 needs starting as root together with --user. With --set-clock, the helper then only steps offsets of 1 s or more."
    )]
    ntp_listen: Option<String>,

    #[arg(
        long,
        default_value_t = 600,
        help = "Seconds after the last time beacon during which --ntp-listen reports the time as synchronized"
    )]
    ntp_max_age: u64,

    #[arg(
        long,
        help = "When started as root, switch to this account before reading the network (e.g. diode)"
    )]
    user: Option<String>,
}

#[derive(Clone)]
struct Packet {
    pkg_type: u8,
    count: u64,
    path_hash: Vec<u8>,
    data_hash: Vec<u8>,
    data: Vec<u8>,
}

fn decode_packet(raw: &[u8]) -> Option<Packet> {
    if raw.len() < HEADER_SIZE {
        return None;
    }
    let pkg_type = std::str::from_utf8(&raw[0..1]).ok()?.parse::<u8>().ok()?;
    let count = std::str::from_utf8(&raw[1..11]).ok()?.parse::<u64>().ok()?;
    Some(Packet {
        pkg_type,
        count,
        path_hash: raw[11..43].to_vec(),
        data_hash: raw[43..75].to_vec(),
        data: raw[75..].to_vec(),
    })
}

struct ReceiveState {
    bytes_transferred: u64,
    file_path: Option<String>,
    file_size: u64,
    parity_per_batch: u64,
    path_hash: Option<Vec<u8>>,
    /// Index of the batch currently being collected.
    current_batch: u64,
    /// Data chunks for the current batch, keyed by absolute chunk count.
    data_buffer: BTreeMap<u64, Vec<u8>>,
    /// Parity shards for the current batch, keyed by index within the batch.
    parity_buffer: BTreeMap<u64, Vec<u8>>,
    bytes_buffered: usize,
    failed: bool,
    output: Option<File>,
    /// Running SHA-256 over the bytes written to `output`. Batches are
    /// finalized strictly in ascending order and each exactly once, so
    /// feeding every written chunk through here yields the digest of the
    /// whole file without re-reading it from disk at END.
    hasher: Sha256,
}

impl ReceiveState {
    fn new() -> Self {
        Self {
            bytes_transferred: 0,
            file_path: None,
            file_size: 0,
            parity_per_batch: 0,
            path_hash: None,
            current_batch: 0,
            data_buffer: BTreeMap::new(),
            parity_buffer: BTreeMap::new(),
            bytes_buffered: 0,
            failed: false,
            output: None,
            hasher: Sha256::new(),
        }
    }
}

struct Stats {
    files_transferred: usize,
    files_failed: usize,
    total_transferred: u64,
}

impl Stats {
    fn new() -> Self {
        Self {
            files_transferred: 0,
            files_failed: 0,
            total_transferred: 0,
        }
    }
}

/// Validate a chunk against the current transfer and the expected payload
/// length for the packet type. A DATA chunk must be 1..=CHUNK_SIZE bytes and
/// a PARITY shard must be exactly SHARD_SIZE bytes. Anything else is a
/// protocol violation and is silently dropped so that an adversarial peer
/// cannot smuggle oversized payloads (e.g. a 64 KB UDP-sized DATA chunk) into
/// the per-batch buffer and trigger the 8 MB safety cap or silent FEC
/// corruption.
///
/// `authenticated` is true when the packet already passed the HMAC check; the
/// tag covers the payload, so the weaker per-chunk MD5 is not recomputed.
fn is_chunk_valid(
    packet: &Packet,
    state: &ReceiveState,
    pkg_type: u8,
    authenticated: bool,
) -> bool {
    if let Some(ph) = &state.path_hash {
        if &packet.path_hash != ph {
            warn!("Path hash mismatch in chunk {}", packet.count);
            return false;
        }
    }
    if pkg_type == PKG_TYPE_DATA && !(1..=CHUNK_SIZE).contains(&packet.data.len()) {
        warn!(
            "DATA chunk {} size {} outside 1..={}",
            packet.count,
            packet.data.len(),
            CHUNK_SIZE
        );
        return false;
    }
    if pkg_type == PKG_TYPE_PARITY && packet.data.len() != SHARD_SIZE {
        warn!(
            "PARITY shard {} size {} != SHARD_SIZE ({})",
            packet.count,
            packet.data.len(),
            SHARD_SIZE
        );
        return false;
    }
    if authenticated {
        return true;
    }
    let expected = md5_hex(&packet.data);
    if expected.as_bytes() != packet.data_hash.as_slice() {
        warn!("Data hash mismatch in chunk {}", packet.count);
        return false;
    }
    true
}

fn batch_for_data(count: u64) -> u64 {
    count / BATCH_DATA_CHUNKS as u64
}

fn batch_for_parity(count: u64) -> u64 {
    count / BATCH_PARITY_CHUNKS as u64
}

fn batch_data_size(batch_idx: u64, file_size: u64) -> usize {
    let total_chunks = file_size.div_ceil(CHUNK_SIZE as u64) as usize;
    let start = batch_idx as usize * BATCH_DATA_CHUNKS;
    if start >= total_chunks {
        0
    } else {
        (total_chunks - start).min(BATCH_DATA_CHUNKS)
    }
}

fn buffer_data(state: &mut ReceiveState, stats: &mut Stats, packet: Packet) {
    if state.data_buffer.contains_key(&packet.count) {
        return;
    }
    if state.bytes_buffered.saturating_add(packet.data.len()) > BUFFER_BYTE_LIMIT {
        let prev = state.file_path.as_deref().unwrap_or("?").to_string();
        error!(
            "Data buffer size limit ({} bytes) exceeded for {:?} (safe: {:?})",
            BUFFER_BYTE_LIMIT,
            prev.as_str(),
            log_safe(&prev)
        );
        state.failed = true;
        return;
    }
    state.bytes_buffered = state.bytes_buffered.saturating_add(packet.data.len());
    state.bytes_transferred = state
        .bytes_transferred
        .saturating_add(packet.data.len() as u64);
    stats.total_transferred = stats
        .total_transferred
        .saturating_add(packet.data.len() as u64);
    state.data_buffer.insert(packet.count, packet.data);
}

fn buffer_parity(state: &mut ReceiveState, packet: Packet, idx_in_batch: u64) {
    if state.parity_buffer.contains_key(&idx_in_batch) {
        return;
    }
    if state.bytes_buffered.saturating_add(packet.data.len()) > BUFFER_BYTE_LIMIT {
        let prev = state.file_path.as_deref().unwrap_or("?").to_string();
        error!(
            "Parity buffer size limit ({} bytes) exceeded for {:?} (safe: {:?})",
            BUFFER_BYTE_LIMIT,
            prev.as_str(),
            log_safe(&prev)
        );
        state.failed = true;
        return;
    }
    state.bytes_buffered = state.bytes_buffered.saturating_add(packet.data.len());
    state.parity_buffer.insert(idx_in_batch, packet.data);
}

fn reset_transfer(state: &mut ReceiveState, stats: &mut Stats, success: bool) {
    if let Some(p) = state.file_path.take() {
        if success {
            stats.files_transferred += 1;
            info!("Finished receiving {:?} (safe: {:?})", p.as_str(), log_safe(&p));
        } else {
            stats.files_failed += 1;
        }
    }
    *state = ReceiveState::new();
}

fn mark_failure(output_dir: &Path, rel_path: &str) {
    let _ = fs::remove_file(output_dir.join(rel_path));
    let failed_path = output_dir.join(format!("{}.failed", rel_path));
    if let Some(parent) = failed_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = OpenOptions::new()
        .create(true)
        .write(true)
        .open(&failed_path);
}

/// Delete `path` without making the caller wait for the filesystem to free
/// its blocks. Unlinking a large file can take seconds (FFS on an SD card),
/// and the packet worker must not stall that long: a START that replaces a
/// big existing file would otherwise overflow the packet queue and lose the
/// first batch. The file is renamed to a hidden sibling, which is quick and
/// frees the name at once, and then unlinked on a separate thread.
fn discard_file(path: &Path) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        let _ = fs::remove_file(path);
        return;
    };
    let doomed = parent.join(format!(
        ".diode-discard.{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    match fs::rename(path, &doomed) {
        Ok(()) => {
            thread::spawn(move || {
                let _ = fs::remove_file(&doomed);
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            let _ = fs::remove_file(path);
        }
    }
}

fn partial_path(output_dir: &Path, rel_path: &str) -> PathBuf {
    output_dir.join(format!("{}.partial", rel_path))
}

fn open_output_file(output_dir: &Path, rel_path: &str, file_size: u64) -> std::io::Result<File> {
    let full = partial_path(output_dir, rel_path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&full)?;
    if file_size > 0 {
        f.set_len(file_size)?;
    }
    Ok(f)
}

fn new_file(
    state: &mut ReceiveState,
    stats: &mut Stats,
    output_dir: &Path,
    path: String,
    size: u64,
    path_hash: Vec<u8>,
    parity_per_batch: u64,
) {
    if state.file_path.as_deref() == Some(path.as_str()) {
        return;
    }
    if state.file_path.is_some() {
        let prev = state.file_path.clone().unwrap();
        error!(
            "Unfinished previous transfer of {} failed",
            log_safe(&prev)
        );
        state.output.take();
        discard_file(&partial_path(output_dir, &prev));
        mark_failure(output_dir, &prev);
        reset_transfer(state, stats, false);
    }
    // Reject any path that would escape the output directory. This blocks
    // both absolute paths (`/etc/passwd`) and relative traversal
    // (`../../etc/passwd`) as well as Windows-style / NUL-bearing inputs.
    if !is_safe_rel_path(&path) {
        error!("Rejected unsafe START path: {:?} (safe: {:?})", path, log_safe(&path));
        stats.files_failed += 1;
        reset_transfer(state, stats, false);
        return;
    }
    if path.contains('\0') {
        error!("Rejected START path containing NUL: {:?} (safe: {:?})", path, log_safe(&path));
        stats.files_failed += 1;
        reset_transfer(state, stats, false);
        return;
    }
    discard_file(&output_dir.join(&path));
    discard_file(&partial_path(output_dir, &path));
    let _ = fs::remove_file(output_dir.join(format!("{}.failed", path)));
    let output = match open_output_file(output_dir, &path, size) {
        Ok(f) => f,
        Err(e) => {
            error!("Failed to open output file {}: {}", log_safe(&path), e);
            stats.files_failed += 1;
            mark_failure(output_dir, &path);
            return;
        }
    };
    state.file_path = Some(path.clone());
    state.path_hash = Some(path_hash);
    state.file_size = size;
    state.parity_per_batch = parity_per_batch;
    state.current_batch = 0;
    state.output = Some(output);
    info!(
        "Receiving file {} (size {}, parity per batch {})",
        log_safe(&path),
        size,
        parity_per_batch
    );
}

/// Reconstruct the current batch from buffered data + parity and write it to
/// `state.output`. Clears the per-batch buffers afterwards. Returns Err if the
/// batch cannot be reconstructed or written.
fn finalize_current_batch(state: &mut ReceiveState) -> Result<(), String> {
    let batch_idx = state.current_batch;
    let file_size = state.file_size;
    let parity_per_batch = state.parity_per_batch as usize;
    let data_size = batch_data_size(batch_idx, file_size);
    if data_size == 0 {
        state.data_buffer.clear();
        state.parity_buffer.clear();
        state.bytes_buffered = 0;
        return Ok(());
    }

    let total_chunks = file_size.div_ceil(CHUNK_SIZE as u64) as usize;
    let remainder = (file_size % CHUNK_SIZE as u64) as usize;
    let last_chunk_size_overall = if remainder == 0 { CHUNK_SIZE } else { remainder };
    let batch_start_chunk = batch_idx as usize * BATCH_DATA_CHUNKS;

    let data_received = state.data_buffer.len();
    let parity_received = state.parity_buffer.len();

    let restored: BTreeMap<usize, Vec<u8>> = if data_received >= data_size {
        BTreeMap::new()
    } else {
        if parity_per_batch == 0 {
            return Err(format!(
                "Batch {} missing {} chunks and FEC is disabled",
                batch_idx,
                data_size - data_received
            ));
        }
        if data_received + parity_received < data_size {
            return Err(format!(
                "Batch {} insufficient: {} data + {} parity, need {}",
                batch_idx, data_received, parity_received, data_size
            ));
        }
        let mut decoder =
            reed_solomon_simd::ReedSolomonDecoder::new(data_size, parity_per_batch, SHARD_SIZE)
                .map_err(|e| format!("FEC decoder for batch {}: {}", batch_idx, e))?;
        let mut padded = vec![0u8; SHARD_SIZE];
        for (&abs_idx, data) in &state.data_buffer {
            let idx_in_batch = (abs_idx as usize).saturating_sub(batch_start_chunk);
            if idx_in_batch >= data_size {
                continue;
            }
            padded.iter_mut().for_each(|b| *b = 0);
            let copy_len = data.len().min(SHARD_SIZE);
            padded[..copy_len].copy_from_slice(&data[..copy_len]);
            decoder
                .add_original_shard(idx_in_batch, &padded)
                .map_err(|e| format!("FEC add_original[{}]: {}", idx_in_batch, e))?;
        }
        for (&idx_in_batch, data) in &state.parity_buffer {
            let idx = idx_in_batch as usize;
            if idx >= parity_per_batch || data.len() < SHARD_SIZE {
                continue;
            }
            decoder
                .add_recovery_shard(idx, &data[..SHARD_SIZE])
                .map_err(|e| format!("FEC add_recovery[{}]: {}", idx, e))?;
        }
        let result = decoder
            .decode()
            .map_err(|e| format!("FEC decode batch {}: {}", batch_idx, e))?;
        let map: BTreeMap<usize, Vec<u8>> = result
            .restored_original_iter()
            .map(|(idx, shard)| (idx, shard.to_vec()))
            .collect();
        info!(
            "FEC reconstructed {} chunk(s) for batch {}",
            map.len(),
            batch_idx
        );
        map
    };

    let file = state
        .output
        .as_mut()
        .ok_or_else(|| "No output file open".to_string())?;
    let offset = batch_start_chunk as u64 * CHUNK_SIZE as u64;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("seek to {}: {}", offset, e))?;

    for i in 0..data_size {
        let abs_idx = (batch_start_chunk + i) as u64;
        let is_final_chunk = batch_start_chunk + i + 1 == total_chunks;
        let expected_len = if is_final_chunk {
            last_chunk_size_overall
        } else {
            CHUNK_SIZE
        };
        let chunk: &[u8] = if let Some(data) = state.data_buffer.get(&abs_idx) {
            if data.len() < expected_len {
                return Err(format!(
                    "Chunk {} too short: {} < {}",
                    abs_idx,
                    data.len(),
                    expected_len
                ));
            }
            &data[..expected_len]
        } else if let Some(shard) = restored.get(&i) {
            if shard.len() < expected_len {
                return Err(format!(
                    "Restored chunk {} too short: {} < {}",
                    abs_idx,
                    shard.len(),
                    expected_len
                ));
            }
            &shard[..expected_len]
        } else {
            return Err(format!("Chunk {} still missing after reconstruction", abs_idx));
        };
        file.write_all(chunk).map_err(|e| format!("write: {}", e))?;
        state.hasher.update(chunk);
    }

    state.data_buffer.clear();
    state.parity_buffer.clear();
    state.bytes_buffered = 0;
    Ok(())
}

/// Finalize the current batch (and any empty intermediate batches) until
/// `current_batch == target_batch`. If a finalization fails, mark `failed`
/// and stop advancing.
fn advance_to_batch(state: &mut ReceiveState, target_batch: u64) {
    while !state.failed && state.current_batch < target_batch {
        if let Err(e) = finalize_current_batch(state) {
            let prev = state.file_path.as_deref().unwrap_or("?").to_string();
            error!(
                "Batch {} finalize failed for {:?} (safe: {:?}): {}",
                state.current_batch,
                prev.as_str(),
                log_safe(&prev),
                e
            );
            state.failed = true;
            return;
        }
        state.current_batch += 1;
    }
}

/// Extract the sender's whole-file SHA-256 from an END packet. The 64 hex
/// characters are split across the two 32-byte hash fields. Returns `None`
/// when both fields are all `0` (a sender that predates the digest), in which
/// case the receiver cannot verify the file end to end.
fn end_digest(packet: &Packet) -> Option<String> {
    let mut raw = Vec::with_capacity(64);
    raw.extend_from_slice(&packet.path_hash);
    raw.extend_from_slice(&packet.data_hash);
    if raw.iter().all(|&b| b == b'0') {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).to_ascii_lowercase())
}

/// Index of the last batch that holds data for a file of `file_size` bytes.
fn last_batch_index(file_size: u64) -> u64 {
    let total_chunks = file_size.div_ceil(CHUNK_SIZE as u64);
    total_chunks.div_ceil(BATCH_DATA_CHUNKS as u64).saturating_sub(1)
}

fn finish_file(
    state: &mut ReceiveState,
    stats: &mut Stats,
    output_dir: &Path,
    expected_sha256: Option<String>,
) {
    let rel_path = match state.file_path.clone() {
        Some(p) => p,
        None => return,
    };
    let safe = log_safe(&rel_path);

    // END may arrive while we are still short of the last batch (every
    // packet of the trailing batch(es) was lost). Walk through the batches
    // that never started so their absence fails the transfer instead of
    // leaving a preallocated, zero-filled tail in a file reported as good.
    if !state.failed {
        let last_batch = last_batch_index(state.file_size);
        if state.current_batch < last_batch {
            advance_to_batch(state, last_batch);
        }
    }

    if !state.failed {
        if let Err(e) = finalize_current_batch(state) {
            error!("Final batch failed for {:?} (safe: {:?}): {}", rel_path, safe, e);
            state.failed = true;
        }
    }

    if let Some(mut f) = state.output.take() {
        let _ = f.flush();
    }

    let partial = partial_path(output_dir, &rel_path);

    if state.failed {
        discard_file(&partial);
        mark_failure(output_dir, &rel_path);
        reset_transfer(state, stats, false);
        return;
    }

    // Digest of everything written, accumulated batch by batch in
    // `finalize_current_batch` so END does not have to re-read the file
    // (which would stall the packet worker for large files). Reaching this
    // point means every batch up to the last one was finalized, so the
    // running hash covers the whole file. When the sender supplied its own
    // SHA-256 in END, a mismatch fails the transfer before the file is
    // published under its final name.
    let digest = hex::encode(std::mem::take(&mut state.hasher).finalize());
    match (&expected_sha256, &digest) {
        (Some(want), got) if want == got => {}
        (Some(want), got) => {
            error!(
                "SHA-256 mismatch for {:?} (safe: {:?}): sender {:?}, receiver {:?}",
                rel_path,
                safe,
                log_safe(want),
                got
            );
            discard_file(&partial);
            mark_failure(output_dir, &rel_path);
            reset_transfer(state, stats, false);
            return;
        }
        (None, _) => warn!(
            "END for {:?} (safe: {:?}) carries no SHA-256 (old sender?); \
             file is not verified end to end",
            rel_path, safe
        ),
    }

    let final_path = output_dir.join(&rel_path);
    if let Err(e) = fs::rename(&partial, &final_path) {
        error!(
            "Failed to rename {:?} (safe: {:?}) -> {:?}: {}",
            rel_path, safe, final_path.display(), e
        );
        discard_file(&partial);
        mark_failure(output_dir, &rel_path);
        reset_transfer(state, stats, false);
        return;
    }

    info!(
        "Received file {:?} (safe: {:?}) size {} SHA-256 {}{}",
        rel_path,
        safe,
        state.file_size,
        digest,
        if expected_sha256.is_some() { " (verified)" } else { "" }
    );

    let failed_path = output_dir.join(format!("{}.failed", rel_path));
    if failed_path.exists() {
        let _ = fs::remove_file(&failed_path);
    }
    reset_transfer(state, stats, true);
}

/// A flow whose most recent fragment arrived longer ago than this is treated
/// as abandoned, so a fresh `count == 0` from a different id may take over.
/// Without it, a single lost fragment would wedge the forwarder for good:
/// an in-progress flow otherwise refuses to be pre-empted (see the re-arm
/// rules in [`forward_udp_packets`]).
const UDP_FLOW_TIMEOUT: Duration = Duration::from_secs(2);

struct UdpForwardState {
    /// First 8 bytes of the sender's per-datagram id. `None` means no flow is
    /// being reassembled.
    current_id: Option<Vec<u8>>,
    full_packet: Vec<u8>,
    previous_count: u64,
    /// The "size" field parsed off the first chunk of the current flow.
    /// Pinned for the lifetime of the flow so an attacker cannot rewrite it
    /// between chunks to truncate or extend the reassembled datagram.
    expected_size: usize,
    /// When the most recently accepted fragment arrived. Only meaningful
    /// while `current_id` is `Some`.
    last_activity: Instant,
}

impl UdpForwardState {
    fn new() -> Self {
        Self {
            current_id: None,
            full_packet: Vec::new(),
            previous_count: 0,
            expected_size: 0,
            last_activity: Instant::now(),
        }
    }

    /// Drop every trace of the in-flight flow. Called after a datagram has
    /// been forwarded and on every path that decides the flow is unusable.
    /// Once `current_id` is `None`, continuation fragments (`count > 0`) can
    /// no longer match, so the remainder of a discarded flow is dropped
    /// without any further bookkeeping.
    fn reset(&mut self) {
        self.current_id = None;
        self.full_packet.clear();
        self.previous_count = 0;
        self.expected_size = 0;
    }
}

fn forward_udp_packets(args: Args, rx: mpsc::Receiver<Packet>) {
    let udp_sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to bind UDP forward socket: {}", e);
            return;
        }
    };
    let port = match args.udp_target_port {
        Some(p) => p,
        None => return,
    };
    info!("Forwarding UDP packets to {}:{}", args.udp_target_ip, port);
    let target = format!("{}:{}", args.udp_target_ip, port);
    let mut fwd = UdpForwardState::new();

    // Emit the fully reassembled datagram and drop the flow. Only ever called
    // once `full_packet.len() == expected_size`, so a partial reassembly can
    // never reach the internal host.
    let forward = |fwd: &mut UdpForwardState, sock: &UdpSocket, target: &str| {
        if let Err(e) = sock.send_to(&fwd.full_packet, target) {
            error!("UDP forward send error: {}", e);
        }
        fwd.reset();
    };

    while let Ok(packet) = rx.recv() {
        // The sender puts the reassembled length in the 32-byte "path hash"
        // field of every packet of the flow. It is validated and pinned on
        // `count == 0`; later fragments must merely agree with the pinned
        // value.
        let declared_size: usize = match std::str::from_utf8(&packet.path_hash)
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        {
            Some(s) => s,
            None => {
                warn!("UDP: unparseable size field, dropping packet");
                continue;
            }
        };
        let id = packet.data_hash[..8].to_vec();
        let count = packet.count;

        if count == 0 {
            if declared_size == 0 || declared_size > UDP_MAX_FORWARD_BYTES {
                warn!(
                    "UDP: declared size {} outside [1, {}], ignoring flow",
                    declared_size, UDP_MAX_FORWARD_BYTES
                );
                continue;
            }
            if packet.data.is_empty()
                || packet.data.len() > CHUNK_SIZE
                || packet.data.len() > declared_size
            {
                warn!(
                    "UDP: first fragment of {} bytes invalid for declared size {}",
                    packet.data.len(),
                    declared_size
                );
                continue;
            }
            // Re-arm rules. A `count == 0` may only take over from a flow
            // that is still in progress if it is a retransmission of that
            // same flow (identical id — the sender repeats each datagram
            // UDP_RESEND times) or if the in-flight flow has gone stale.
            // Otherwise an on-link host could destroy any multi-fragment
            // reassembly at will simply by emitting `count == 0` packets.
            if let Some(current) = fwd.current_id.as_deref() {
                let same_flow = current == id.as_slice();
                let stale = fwd.last_activity.elapsed() > UDP_FLOW_TIMEOUT;
                if !same_flow && !stale {
                    warn!(
                        "UDP: count==0 from a different id while {} of {} bytes \
                         are still in flight; ignoring the new flow",
                        fwd.full_packet.len(),
                        fwd.expected_size
                    );
                    continue;
                }
                if !same_flow {
                    warn!(
                        "UDP: abandoning stale flow ({} of {} bytes) in favour \
                         of a new one",
                        fwd.full_packet.len(),
                        fwd.expected_size
                    );
                }
            }
            fwd.reset();
            fwd.current_id = Some(id);
            fwd.expected_size = declared_size;
            fwd.full_packet.extend_from_slice(&packet.data);
            fwd.last_activity = Instant::now();
            // A datagram that fits in a single fragment completes here.
            if fwd.full_packet.len() == fwd.expected_size {
                forward(&mut fwd, &udp_sock, &target);
            }
            continue;
        }

        // Continuation fragment: must belong to the in-flight flow and be the
        // immediate successor of the last accepted fragment. Anything else
        // (duplicate, gap, foreign id, no flow at all) is dropped without
        // touching the flow, so stray traffic cannot perturb reassembly.
        if fwd.current_id.as_deref() != Some(id.as_slice()) || count != fwd.previous_count + 1 {
            continue;
        }
        if declared_size != fwd.expected_size {
            warn!(
                "UDP: fragment {} declares size {} but flow is pinned to {}; dropping it",
                count, declared_size, fwd.expected_size
            );
            continue;
        }
        let remaining = fwd.expected_size - fwd.full_packet.len();
        if packet.data.is_empty() || packet.data.len() > CHUNK_SIZE || packet.data.len() > remaining
        {
            warn!(
                "UDP: fragment {} of {} bytes invalid for {} remaining; dropping flow",
                count,
                packet.data.len(),
                remaining
            );
            fwd.reset();
            continue;
        }
        fwd.full_packet.extend_from_slice(&packet.data);
        fwd.previous_count = count;
        fwd.last_activity = Instant::now();
        if fwd.full_packet.len() == fwd.expected_size {
            forward(&mut fwd, &udp_sock, &target);
        }
    }
}

#[cfg(feature = "arduino")]
struct Display {
    port: Box<dyn serialport::SerialPort>,
    /// Last frame written and when, to skip redundant writes.
    last_frame: Option<(String, Instant)>,
}

#[cfg(feature = "arduino")]
impl Display {
    /// Interval between display frames. The Arduino only has a 64-byte
    /// serial buffer and drains it at the speed of the HD44780 over I2C
    /// (roughly 500 chars/s), while the serial link delivers ~3840 bytes/s.
    /// A frame is 34 bytes, so two frames written back to back overflow the
    /// buffer and bytes are lost. A lost `\n` swaps the two rows until the
    /// Arduino is reset. Frames are therefore only ever written from the
    /// display thread, one per interval, never directly from the packet path.
    const INTERVAL: Duration = Duration::from_millis(250);
    /// An unchanged frame is rewritten this often, so the display fills in
    /// again after the Arduino was reset or power-cycled.
    const REFRESH: Duration = Duration::from_secs(5);

    fn new(device: &str) -> Option<Self> {
        match serialport::new(device, 38400).timeout(Duration::from_secs(1)).open() {
            Ok(port) => {
                // Opening the serial port toggles DTR, which resets most
                // Arduino boards. Wait for the bootloader to hand control
                // back to the sketch before sending anything.
                thread::sleep(Duration::from_secs(2));
                Some(Self { port, last_frame: None })
            }
            Err(e) => {
                error!("Failed to open serial port {}: {}", device, e);
                None
            }
        }
    }

    /// Build the 34-byte frame: 16 chars + `\n` + 16 chars + `\n`.
    ///
    /// The only control character the sketch is guaranteed to understand is
    /// `\n`, which toggles between row 0 and row 1. Every frame must contain
    /// exactly two of them so that it ends on the row it started on. Do not
    /// send `\r`: sketches flashed before it was added to
    /// `SerialMonitor.ino` print it as a character, which leaves one toggle
    /// per frame and puts line 2 on both rows.
    fn frame(stats: &Stats, state: &ReceiveState) -> String {
        let data_mb = (stats.total_transferred as f64) / 1024.0 / 1024.0;
        let (state_str, progress_str) = if state.file_path.is_some() {
            let progress = if state.file_size == 0 {
                100
            } else {
                ((state.bytes_transferred as f64 / state.file_size as f64) * 100.0) as i32
            };
            ("Rx   ", format!(" {:>3}%", progress))
        } else {
            ("Wait ", "     ".to_string())
        };
        let line1_raw = format!(
            "{}{:>3}F {:>2}E",
            state_str, stats.files_transferred, stats.files_failed
        );
        let line2_raw = format!("{:>5.1}MB{}", data_mb, progress_str);
        format!("{:<16.16}\n{:<16.16}\n", line1_raw, line2_raw)
    }

    /// Write `frame` unless it is already on the display and still fresh.
    fn show(&mut self, frame: String) {
        let now = Instant::now();
        if let Some((last, at)) = &self.last_frame {
            if *last == frame && now.duration_since(*at) < Self::REFRESH {
                return;
            }
        }
        let _ = self.port.write_all(frame.as_bytes());
        let _ = self.port.flush();
        self.last_frame = Some((frame, now));
    }

    /// Redraw the display from the shared state, forever. The two locks are
    /// taken together in the same order as the packet worker (state, then
    /// stats) and released before the slow serial write.
    fn run(mut self, stats: Arc<Mutex<Stats>>, state: Arc<Mutex<ReceiveState>>) {
        loop {
            let frame = {
                let state = state.lock().unwrap_or_else(|p| p.into_inner());
                let stats = stats.lock().unwrap_or_else(|p| p.into_inner());
                Self::frame(&stats, &state)
            };
            self.show(frame);
            thread::sleep(Self::INTERVAL);
        }
    }
}

fn main() {
    let args = Args::parse();
    init_logger();

    // Privileges are sorted out first, while the process is single-threaded
    // and before any file or socket is opened.
    let is_root = unsafe { libc::geteuid() } == 0;
    if args.set_clock && !is_root {
        error!("--set-clock needs to be started as root (together with --user)");
        std::process::exit(1);
    }
    let user = match args.user.as_deref() {
        Some(name) if is_root => Some(clock::lookup_user(name)),
        Some(name) => {
            warn!("Not running as root; ignoring --user {}", name);
            None
        }
        None if is_root => {
            warn!("Running as root; pass --user to drop privileges");
            None
        }
        None => None,
    };
    let mut clock_sync = None;
    if args.set_clock && user.is_some() {
        clock_sync = Some(clock::spawn_helper(args.ntp_listen.is_some()));
    }
    // The NTP socket is bound after the helper is forked, so the helper does
    // not inherit it, and before privileges are dropped, since port 123 is
    // reserved for root.
    let ntp_sock = args.ntp_listen.as_deref().map(|addr| match UdpSocket::bind(addr) {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to bind NTP socket {} - {}", addr, e);
            std::process::exit(1);
        }
    });
    if let Some(user) = &user {
        clock::drop_to(user);
    }

    let output_dir = PathBuf::from(&args.directory);
    if let Err(e) = fs::create_dir_all(&output_dir) {
        error!("Failed to create directory {}: {}", output_dir.display(), e);
        std::process::exit(1);
    }

    let sock = match UdpSocket::bind((args.bind_subnet.as_str(), args.bind_port)) {
        Ok(s) => s,
        Err(e) => {
            error!(
                "Failed to bind socket {}:{} - {}",
                args.bind_subnet, args.bind_port, e
            );
            std::process::exit(1);
        }
    };
    let _ = sock.set_broadcast(true);
    tune_rcvbuf(&sock, args.rcvbuf);

    let auth: Option<Arc<PacketAuth>> = load_auth(args.key_file.as_deref());
    let authenticated = auth.is_some();
    debug_assert!(HEADER_SIZE + SHARD_SIZE + SEAL_OVERHEAD <= MAX_WIRE_PACKET);
    if clock_sync.is_some() && !authenticated {
        warn!(
            "--set-clock without --key-file: any host that can send to the diode link \
             can set this clock"
        );
    }
    if ntp_sock.is_some() && !authenticated {
        warn!(
            "--ntp-listen without --key-file: any host that can send to the diode link \
             can set the time served over NTP"
        );
    }

    let ntp_time: Option<ntp::SharedTime> = ntp_sock.map(|s| {
        let shared: ntp::SharedTime = Arc::new(Mutex::new(None));
        let served = Arc::clone(&shared);
        let max_age = Duration::from_secs(args.ntp_max_age);
        info!(
            "Serving the sender's time over NTP on {}",
            args.ntp_listen.as_deref().unwrap_or_default()
        );
        thread::spawn(move || ntp::serve(s, served, max_age));
        shared
    });
    let mut beacons = clock::BeaconFilter::new();

    // Each packet carries the moment it came off the socket, so a TIME
    // beacon can be corrected for the time it waited in the queue.
    let (pkt_tx, pkt_rx) = mpsc::sync_channel::<(Vec<u8>, Instant)>(PACKET_QUEUE_LEN);
    let (udp_tx, udp_rx) = mpsc::sync_channel::<Packet>(UDP_QUEUE_LEN);

    let listen_sock = sock.try_clone().expect("clone socket");
    thread::spawn(move || {
        let mut buf = vec![0u8; 65535];
        let mut drops = DropLog::new();
        loop {
            match listen_sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    // Authenticate and decrypt here, on the socket thread,
                    // so forged packets never reach the queue or the worker.
                    let body = if n > MAX_WIRE_PACKET {
                        drops.oversize += 1;
                        None
                    } else if let Some(auth) = &auth {
                        let body = auth.open(&mut buf[..n]);
                        if body.is_none() {
                            drops.bad_tag += 1;
                        }
                        body
                    } else {
                        // No key here: plain packets pass unchecked, but
                        // an encrypted one cannot be read without the key.
                        if is_sealed(&buf[..n]) {
                            drops.no_key += 1;
                            None
                        } else {
                            Some(&buf[..n])
                        }
                    };
                    if let Some(body) = body {
                        match pkt_tx.try_send((body.to_vec(), Instant::now())) {
                            Ok(()) => {}
                            Err(mpsc::TrySendError::Full(_)) => drops.queue_full += 1,
                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                        }
                    }
                    drops.report();
                }
                Err(e) => error!("Recv error: {}", e),
            }
        }
    });

    let udp_forwarding_enabled = args.udp_target_port.is_some();
    if udp_forwarding_enabled {
        let args_clone = args.clone();
        thread::spawn(move || forward_udp_packets(args_clone, udp_rx));
    }

    let stats = Arc::new(Mutex::new(Stats::new()));
    let state = Arc::new(Mutex::new(ReceiveState::new()));

    #[cfg(feature = "arduino")]
    if let Some(display) = args.arduino.as_deref().and_then(Display::new) {
        let stats = Arc::clone(&stats);
        let state = Arc::clone(&state);
        thread::spawn(move || display.run(stats, state));
    }
    #[cfg(not(feature = "arduino"))]
    {
        if args.arduino.is_some() {
            warn!("Arduino support requested but binary was built without the 'arduino' feature");
        }
    }

    let output_dir_worker = output_dir.clone();
    let stats_worker = Arc::clone(&stats);
    let state_worker = Arc::clone(&state);

    let worker = thread::spawn(move || {
        while let Ok((raw, arrived)) = pkt_rx.recv() {
            let packet = match decode_packet(&raw) {
                Some(p) => p,
                None => {
                    error!("Failed to decode packet");
                    continue;
                }
            };
            // TIME beacons are handled apart from file transfers and never
            // touch the transfer state. Without --set-clock and --ntp-listen
            // they are ignored.
            if is_time_packet(packet.pkg_type, &packet.data) {
                if clock_sync.is_some() || ntp_time.is_some() {
                    match decode_time_fields(&packet.path_hash, &packet.data_hash) {
                        Some(t) if beacons.accept(t) => {
                            if let Some(sync) = clock_sync.as_mut() {
                                sync.on_beacon(t, arrived);
                            }
                            if let Some(shared) = &ntp_time {
                                *shared.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(ntp::TimeRef { sender_time: t, arrived });
                            }
                        }
                        Some(_) => {}
                        None => warn!("Malformed time beacon dropped"),
                    }
                }
                continue;
            }
            let pkt_type = packet.pkg_type;
            // Poisoned-lock recovery (see below in the match).
            let mut state_guard = match state_worker.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    error!(
                        "State lock poisoned (a prior handler panicked); \
                         resetting in-flight transfer and dropping this packet"
                    );
                    // Take the inner value (always sound), sanitize it, drop
                    // the poisoned guard (which resets the poison bit as a
                    // side-effect of being dropped by the std runtime), then
                    // re-acquire the lock in a fresh state object.
                    let mut inner = poisoned.into_inner();
                    if let Some(p) = inner.file_path.take() {
                        let _ = fs::remove_file(partial_path(&output_dir_worker, &p));
                    }
                    *inner = ReceiveState::new();
                    drop(inner);
                    // After dropping the poisoned guard, the lock is clean.
                    state_worker.lock().map(|g| g).unwrap_or_else(|p| {
                        // Should be unreachable: we just dropped the only
                        // holder. Defensive fall-through.
                        error!("Re-locked a still-poisoned lock (should be unreachable)");
                        p.into_inner()
                    })
                }
            };
            let mut stats_guard = match stats_worker.lock() {
                Ok(g) => g,
                Err(poisoned) => {
                    error!("Stats lock poisoned; recovering");
                    drop(poisoned.into_inner());
                    stats_worker.lock().map(|g| g).unwrap_or_else(|p| {
                        error!("Re-locked a still-poisoned stats lock (should be unreachable)");
                        p.into_inner()
                    })
                }
            };
            match pkt_type {
                PKG_TYPE_START => {
                    let path = String::from_utf8_lossy(&packet.data).into_owned();
                    let parity_per_batch =
                        decode_parity_field(&packet.data_hash).unwrap_or(0);
                    new_file(
                        &mut state_guard,
                        &mut stats_guard,
                        &output_dir_worker,
                        path,
                        packet.count,
                        packet.path_hash.clone(),
                        parity_per_batch,
                    );
                }
                PKG_TYPE_DATA if state_guard.file_path.is_some() => {
                    if !state_guard.failed && is_chunk_valid(&packet, &state_guard, PKG_TYPE_DATA, authenticated) {
                        let batch = batch_for_data(packet.count);
                        if batch > state_guard.current_batch {
                            advance_to_batch(&mut state_guard, batch);
                        }
                        if !state_guard.failed && batch == state_guard.current_batch {
                            buffer_data(&mut state_guard, &mut stats_guard, packet);
                        }
                    }
                }
                PKG_TYPE_PARITY if state_guard.file_path.is_some() => {
                    if !state_guard.failed && is_chunk_valid(&packet, &state_guard, PKG_TYPE_PARITY, authenticated) {
                        let batch = batch_for_parity(packet.count);
                        if batch > state_guard.current_batch {
                            advance_to_batch(&mut state_guard, batch);
                        }
                        if !state_guard.failed && batch == state_guard.current_batch {
                            let idx_in_batch =
                                packet.count % BATCH_PARITY_CHUNKS as u64;
                            buffer_parity(&mut state_guard, packet, idx_in_batch);
                        }
                    }
                }
                PKG_TYPE_END if state_guard.file_path.is_some() => {
                    let expected = end_digest(&packet);
                    finish_file(
                        &mut state_guard,
                        &mut stats_guard,
                        &output_dir_worker,
                        expected,
                    );
                }
                PKG_TYPE_UDP if udp_forwarding_enabled => {
                    stats_guard.total_transferred += packet.data.len() as u64;
                    // Full queue: drop the fragment; its flow then fails
                    // reassembly and is discarded by the forwarder.
                    let _ = udp_tx.try_send(packet);
                }
                _ => {}
            }
            drop(state_guard);
            drop(stats_guard);
        }
    });

    let _ = worker.join();
}

fn tune_rcvbuf(sock: &UdpSocket, want: i32) {
    let fd = sock.as_raw_fd();
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &want as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        warn!(
            "setsockopt(SO_RCVBUF, {}) failed: {}",
            want,
            std::io::Error::last_os_error()
        );
    }

    let mut got: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &mut got as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if rc == 0 {
        info!("SO_RCVBUF requested {} bytes, kernel granted {} bytes", want, got);
    } else {
        warn!(
            "getsockopt(SO_RCVBUF) failed: {}",
            std::io::Error::last_os_error()
        );
    }
}

# Data Diode - OpenCode Agent Instructions

## Project Overview

Rust-based data diode for OpenBSD/Raspberry Pi. Two binaries (`diode_send`, `diode_receive`) transfer files via serial/UDP through a unidirectional fiber optic link with hash verification.

## Package Structure

- **Monorepo with 2 Rust crates:**
  - `diode_send/src/main.rs` - sender daemon
  - `diode_receive/src/main.rs` - receiver daemon (with optional Arduino LCD support)
  - Root `Cargo.toml` defines workspace

## Developer Commands

```bash
# Build both binaries
cargo build --release

# Build receive binary with Arduino feature (for serial LCD support)
cargo build --release --features arduino --package diode-receive

# Run sender
cargo run --release --bin diode_send -- --directory /path/to/send --target-subnet 10.125.125.255 --target-port 5005

# Run receiver (without Arduino)
cargo run --release --bin diode_receive -- --directory /path/to/receive --bind-subnet 10.125.125.255 --bind-port 5005

# Run receiver (with Arduino LCD on /dev/cuaU0)
cargo run --release --bin diode_receive --features arduino -- --directory /path/to/receive --arduino /dev/cuaU0
```

## File Utilities (`bin/`)

- `bin/split_files <dir>` - Split files >10MB into chunks, creates SHA256 manifest
- `bin/merge_files <dir>` - Reassemble split files, verify against SHA256

These are used for large file transfers through the diode to minimize retransmission overhead.

## Deployment Architecture

**Sender (online network):**
- Installs `diode_send` binary to `/usr/local/bin/`
- Uses `etc/rc.d/diode_send` (OpenBSD) or `etc/systemd/diode-send.service` (Linux)
- Directory: `/home/diode/send`

**Receiver (air-gapped internal network):**
- Installs `diode_receive` binary to `/usr/local/bin/`
- Uses `etc/rc.d/diode_receive` (OpenBSD) or `etc/systemd/diode-receive.service` (Linux)
- Directory: `/home/diode/receive`
- Arduino optional: `--arduino /dev/cuaU0`

**Network:**
- Default broadcast subnet: `10.125.125.255`
- Default port: `5005`
- UDP forwarding: Sender listens on `--udp-port`, receiver forwards to `--udp-target-ip` and `--udp-target-port`

## Build Artifacts

- `target/` contains compiled binaries (checked into git for convenience)
- Binaries in `bin/` are pre-built releases

## Update Flow for OpenBSD Maintenance

When updating OpenBSD on the diode machines:

1. Always **update sender first** (`sysupgrade` + `pkg_add -u`)
2. Download new release files: `wget -nH -nc -r --no-parent https://cdn.openbsd.org/pub/OpenBSD/<VERSION>/arm64/`
3. Use `bin/split_files` on files >10MB before transfer
4. Transfer through diode
5. Use `bin/merge_files` on receiver
6. Update receiver packages (ensure Python dependencies transferred before upgrading receiver OS)
7. Run `sysupgrade` on receiver

Configuration file `etc/openbsd-mirror.conf` tracks which packages to download via `bin/download_packages` Python script.

## Key Technical Details

- **Chunk size:** 940 bytes, batched in groups of 1000 data packets per FEC
  batch (see `BATCH_DATA_CHUNKS` / `BATCH_PARITY_CHUNKS` in `diode_common`).
- **FEC:** 100 Reed-Solomon parity shards per 1000 data chunks. The receiver
  reconstructs lost data chunks from parity.
- **Control-packet resend:** START and END are retransmitted 3 times; UDP
  forward chunks are retransmitted 2 times as a whole flow.
- **Hash verification:** MD5 (`md-5`) on the wire for per-chunk integrity.
  The receiver additionally computes a SHA-256 of the finalized output file
  and logs it (see `finish_file` in `diode_receive/src/main.rs`). Use that
  digest for any consumer-side integrity check. The sender puts its own
  SHA-256 of the file in the two hash fields of the END packet; the receiver
  compares it before renaming `<name>.partial` and fails the transfer on a
  mismatch or if any batch never arrived. An END with all-zero hash fields
  (older sender) is accepted with a warning. (`bin/merge_files` performs
  a SHA-256 verification step against the manifest produced by
  `bin/split_files`.)
- **Packet encryption and authentication (optional):** `--key-file` on both
  daemons enables AES-256-CTR plus a 16-byte HMAC-SHA256 tag on every packet
  (`diode_common/src/auth.rs`, layout documented at the top of that file).
  Sealed packets have their type digit raised by 5 (`0..=4` becomes `5..=9`)
  and are 32 bytes longer. A receiver with a key drops unsealed or wrongly
  tagged packets on the socket thread and skips the per-chunk MD5; a receiver
  without a key drops sealed packets. A configured but unusable key file is
  fatal. Every packet must be sealed with a fresh IV: never resend a sealed
  buffer, always go through `send_to_blocking`.
- **Time beacons (optional):** `diode_send --send-time <secs>` sends its
  clock while no file was found in the last scan. On the wire a beacon is an
  END packet with an empty payload (no free type digit; see
  `encode_time_packet` in `diode_common/src/proto.rs`). `diode_receive
  --set-clock --user <name>` must start as root: it forks a root helper
  (`diode_receive/src/clock.rs`) before opening anything, then drops to
  `<name>`. Only beacons that pass `BeaconFilter` (plausible and strictly
  newer than the last accepted one) are used. `--ntp-listen <addr:port>`
  (`diode_receive/src/ntp.rs`) answers NTP client requests with the last
  beacon's time plus monotonic time since it arrived, so a local ntpd can
  use `server 127.0.0.1 trusted`; replies are unsynchronized (LI=3) once the
  beacon is older than `--ntp-max-age`. The NTP socket is bound after the
  helper fork and before the privilege drop. With both flags, the helper
  only steps offsets >= 1 s and leaves slewing to ntpd. All of this is off
  by default.
- **Queues are bounded:** receiver packet queue, receiver UDP-forward queue
  and sender UDP-forward queue drop on overflow; do not switch them back to
  unbounded channels.
- **Logging:** Dual console + syslog output. Strings that come from remote
  START payloads are run through `log_safe()` before being interpolated
  into a `log::!` macro — do not bypass that guard.

## Hardware Notes

- **USB Ethernet chipset:** ASIX AX88179 required for OpenBSD `axen0` driver
- **Arduino:** Optional LCD display on `/dev/cuaU0` (OpenBSD) or `/dev/ttyUSB0/USB1` (Linux)
- **LCD protocol:** `diode_receive` sends `<16 chars>\n<16 chars>\n` per frame,
  from a dedicated thread, at most one frame per 250 ms. `\n` toggles the LCD
  row. Do not send `\r`: deployed Arduinos may run a sketch that predates it,
  and they then show line 2 on both rows. Releases ship the sketch as
  `arduino_lcd-<board>.hex` (built by the `firmware` job in `release.yml`).
- **USB ports:** Use USB 3 (blue) for best performance

## Known Issues

- After major OpenBSD version changes, `download_packages` may fail dependency resolution - clear config section and use `*` versioning
- `axen0` interface inactive: run `sh /etc/netstart /etc/hostname.axen0` or reboot

## Testing

### Automated loopback test: `./test_diode.sh`

Runs an end-to-end sender + receiver pair on `127.0.0.1:9999` against
freshly-generated 10 MB and 100 MB random files. The script:

1. Wipes `/tmp/test_send` and `/tmp/test_recv`.
2. Creates the two test files with `dd if=/dev/urandom`.
3. Records their MD5 sums.
4. Spawns `target/release/diode_receive` and `target/release/diode_send`.
5. Polls `/tmp/test_recv` for the final file names (the receiver writes to
   `<name>.partial` while batches stream in and only renames to the final
   name on END, so the polling does not race the in-flight transfer).
6. Kills both daemons, re-hashes the received files, and exits non-zero on
   any mismatch or timeout (300 s).

Requirements: a release build (`cargo build --release`). The script reads
the binaries straight from `target/release/`.

Use this as the default regression check after any change to the wire
format, sender, or receiver. For coverage of larger files, increase the
`bs`/`count` arguments to `dd` near the top of the script.

### Manual testing

When loopback is not sufficient (e.g., real serial/diode hardware):

1. Start receiver
2. Start sender
3. Drop test file in sender directory
4. Verify hash match and file appears in receiver directory

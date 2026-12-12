//! Serving the sender's time over NTP (`--ntp-listen`).
//!
//! OpenBSD's ntpd only serves time after it has synced to a `server` or
//! `sensor` of its own, and it cannot be told to trust the local clock. With
//! `--ntp-listen 127.0.0.1:123` the receiver therefore answers NTP client
//! requests itself, so a local ntpd can use it as `server 127.0.0.1 trusted`,
//! discipline this host's clock and serve the internal network.
//!
//! The time served is the sender time of the last accepted TIME beacon plus
//! the monotonic time elapsed since it came off the socket; it does not
//! depend on the system clock, so ntpd measures the real offset. Once the
//! last beacon is older than `--ntp-max-age`, or before the first one
//! arrives, replies carry the "not synchronized" leap indicator and clients
//! stop using this source.
//!
//! Only client-mode requests are answered. Nothing from a request is logged.

use std::net::UdpSocket;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::error;

const NTP_PACKET_LEN: usize = 48;

/// Seconds from the NTP epoch (1900-01-01) to the Unix epoch.
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

const MODE_CLIENT: u8 = 3;
const MODE_SERVER: u8 = 4;
const LI_NONE: u8 = 0;
const LI_ALARM: u8 = 3;

/// The sender is synced to NTP servers on the online network; it is not a
/// reference clock itself, so this source claims stratum 2.
const STRATUM: u8 = 2;
const STRATUM_UNSYNCED: u8 = 16;

/// log2 seconds; about one microsecond, the resolution of the clocks read.
const PRECISION: i8 = -20;

const REFID: [u8; 4] = *b"DIOD";

/// Assumed error of a beacon on arrival: the sender's own NTP error plus the
/// unknown one-way delay through the diode.
const BASE_DISPERSION: f64 = 0.010;

/// Frequency tolerance of the local monotonic clock (PHI in RFC 5905).
const PHI: f64 = 15e-6;

/// The last accepted beacon: the sender's time and when it came off the socket.
#[derive(Clone, Copy, Debug)]
pub struct TimeRef {
    pub sender_time: Duration,
    pub arrived: Instant,
}

impl TimeRef {
    /// The sender's time at the local instant `at`.
    fn time_at(&self, at: Instant) -> Duration {
        self.sender_time + at.saturating_duration_since(self.arrived)
    }
}

pub type SharedTime = Arc<Mutex<Option<TimeRef>>>;

/// Answer NTP requests on `sock` forever.
pub fn serve(sock: UdpSocket, time: SharedTime, max_age: Duration) {
    let mut buf = [0u8; 512];
    loop {
        let (n, peer) = match sock.recv_from(&mut buf) {
            Ok(r) => r,
            Err(e) => {
                error!("NTP recv error: {}", e);
                continue;
            }
        };
        let received = Instant::now();
        let current = *time.lock().unwrap_or_else(|p| p.into_inner());
        let Some(reply) = build_reply(&buf[..n], current, received, Instant::now(), max_age) else {
            continue;
        };
        if let Err(e) = sock.send_to(&reply, peer) {
            error!("NTP send error: {}", e);
        }
    }
}

/// Build the reply to `query`, received at `received` and sent at `sent`.
/// `None` if `query` is not an NTP client request.
fn build_reply(
    query: &[u8],
    time: Option<TimeRef>,
    received: Instant,
    sent: Instant,
    max_age: Duration,
) -> Option<[u8; NTP_PACKET_LEN]> {
    if query.len() < NTP_PACKET_LEN {
        return None;
    }
    let version = (query[0] >> 3) & 0x7;
    if query[0] & 0x7 != MODE_CLIENT || !(1..=4).contains(&version) {
        return None;
    }
    let fresh = time.is_some_and(|t| received.saturating_duration_since(t.arrived) <= max_age);
    let (li, stratum) = if fresh {
        (LI_NONE, STRATUM)
    } else {
        (LI_ALARM, STRATUM_UNSYNCED)
    };

    let mut r = [0u8; NTP_PACKET_LEN];
    r[0] = (li << 6) | (version << 3) | MODE_SERVER;
    r[1] = stratum;
    r[2] = query[2];
    r[3] = PRECISION as u8;
    // Root delay (bytes 4..8) stays 0: the delay to the sender's own source
    // is unknown and folded into the dispersion.
    r[12..16].copy_from_slice(&REFID);
    r[24..32].copy_from_slice(&query[40..48]);
    if let Some(t) = time {
        let age = received.saturating_duration_since(t.arrived).as_secs_f64();
        r[8..12].copy_from_slice(&ntp_short(BASE_DISPERSION + PHI * age).to_be_bytes());
        r[16..24].copy_from_slice(&ntp_timestamp(t.sender_time).to_be_bytes());
        r[32..40].copy_from_slice(&ntp_timestamp(t.time_at(received)).to_be_bytes());
        r[40..48].copy_from_slice(&ntp_timestamp(t.time_at(sent)).to_be_bytes());
    }
    Some(r)
}

/// Unix time as a 64-bit NTP timestamp. Seconds wrap into the next NTP era
/// in 2036, as RFC 5905 intends.
fn ntp_timestamp(since_unix: Duration) -> u64 {
    let secs = (since_unix.as_secs() + NTP_UNIX_OFFSET) as u32 as u64;
    let frac = ((since_unix.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs << 32) | frac
}

/// Seconds as an NTP short format (16.16 fixed point), saturating.
fn ntp_short(secs: f64) -> u32 {
    (secs * 65536.0).clamp(0.0, u32::MAX as f64) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(first: u8) -> [u8; NTP_PACKET_LEN] {
        let mut q = [0u8; NTP_PACKET_LEN];
        q[0] = first;
        q[2] = 6;
        q[40..48].copy_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
        q
    }

    fn ts(r: &[u8], at: usize) -> u64 {
        u64::from_be_bytes(r[at..at + 8].try_into().unwrap())
    }

    const MAX_AGE: Duration = Duration::from_secs(600);

    #[test]
    fn timestamp_conversion() {
        assert_eq!(ntp_timestamp(Duration::ZERO), NTP_UNIX_OFFSET << 32);
        assert_eq!(
            ntp_timestamp(Duration::new(1, 500_000_000)),
            ((NTP_UNIX_OFFSET + 1) << 32) | 0x8000_0000
        );
        // 2036-02-07 06:28:16 UTC starts NTP era 1.
        assert_eq!(ntp_timestamp(Duration::from_secs((1 << 32) - NTP_UNIX_OFFSET)), 0);
    }

    #[test]
    fn reply_from_fresh_beacon() {
        let arrived = Instant::now();
        let t = TimeRef { sender_time: Duration::new(1_800_000_000, 250_000_000), arrived };
        let received = arrived + Duration::from_secs(10);
        let sent = received + Duration::from_millis(1);
        // Version 4, client mode.
        let r = build_reply(&query(0x23), Some(t), received, sent, MAX_AGE).unwrap();
        assert_eq!(r[0], (LI_NONE << 6) | (4 << 3) | MODE_SERVER);
        assert_eq!(r[1], STRATUM);
        assert_eq!(r[2], 6);
        assert_eq!(&r[12..16], b"DIOD");
        assert_eq!(ts(&r, 16), ntp_timestamp(t.sender_time));
        assert_eq!(ts(&r, 24), 0x0102_0304_0506_0708);
        assert_eq!(ts(&r, 32), ntp_timestamp(Duration::new(1_800_000_010, 250_000_000)));
        assert_eq!(ts(&r, 40), ntp_timestamp(Duration::new(1_800_000_010, 251_000_000)));
        let disp = u32::from_be_bytes(r[8..12].try_into().unwrap());
        assert!(disp >= ntp_short(BASE_DISPERSION));
    }

    #[test]
    fn version_is_echoed() {
        let t = TimeRef { sender_time: Duration::from_secs(1_800_000_000), arrived: Instant::now() };
        let r = build_reply(&query(0x1b), Some(t), t.arrived, t.arrived, MAX_AGE).unwrap();
        assert_eq!((r[0] >> 3) & 7, 3);
    }

    #[test]
    fn stale_or_missing_beacon_is_unsynchronized() {
        let arrived = Instant::now();
        let t = TimeRef { sender_time: Duration::from_secs(1_800_000_000), arrived };
        let late = arrived + MAX_AGE + Duration::from_secs(1);
        let r = build_reply(&query(0x23), Some(t), late, late, MAX_AGE).unwrap();
        assert_eq!(r[0] >> 6, LI_ALARM);
        assert_eq!(r[1], STRATUM_UNSYNCED);

        let r = build_reply(&query(0x23), None, arrived, arrived, MAX_AGE).unwrap();
        assert_eq!(r[0] >> 6, LI_ALARM);
        assert_eq!(ts(&r, 40), 0);
    }

    #[test]
    fn non_client_requests_are_ignored() {
        let now = Instant::now();
        // Too short.
        assert!(build_reply(&query(0x23)[..47], None, now, now, MAX_AGE).is_none());
        // Server, broadcast and symmetric-active modes.
        for first in [0x24, 0x25, 0x21] {
            assert!(build_reply(&query(first), None, now, now, MAX_AGE).is_none());
        }
        // Version 0 and 5.
        for first in [0x03, 0x2b] {
            assert!(build_reply(&query(first), None, now, now, MAX_AGE).is_none());
        }
    }
}

//! Optional per-packet encryption and authentication with a pre-shared key.
//!
//! When both daemons are started with `--key-file`, the sender encrypts
//! every datagram with AES-256-CTR and appends a truncated HMAC-SHA256 tag
//! (encrypt-then-MAC). The receiver drops every datagram whose tag does not
//! verify before decrypting or decoding it. Without a key the wire format is
//! unchanged and nothing is encrypted or checked.
//!
//! Sealed packet layout:
//!
//! ```text
//! [type digit + 5][16-byte IV][AES-256-CTR(rest of the packet)][16-byte tag]
//! ```
//!
//! * The leading type digit is raised by [`SEALED_TYPE_OFFSET`] (`0..=4`
//!   becomes `5..=9`), so a sealed packet is recognisable without the key.
//!   It is the only part of the packet left in clear: counters, hashes, file
//!   names and payload are all encrypted.
//! * The IV is `session id (8 random bytes, new per process start) ||
//!   packet counter (6 bytes) || 0x0000`. The last two bytes are the CTR
//!   block counter, so every packet gets its own, never-reused keystream.
//! * The tag is HMAC-SHA256 over everything before it, truncated to 16
//!   bytes.
//!
//! The encryption key and the MAC key are derived separately from the
//! pre-shared key. This does not protect against replay of packets captured
//! earlier on the link, and it does not help once the sender host (which
//! holds the key) is compromised.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use aes::Aes256;
use ctr::cipher::{InnerIvInit, KeyInit, StreamCipher, StreamCipherCoreWrapper};
use hmac::{Hmac, Mac};
use log::{error, info, warn};
use sha2::Sha256;

/// Bytes of HMAC-SHA256 output appended to each packet.
pub const TAG_LEN: usize = 16;

/// Bytes of IV inserted after the type digit.
pub const IV_LEN: usize = 16;

/// How much longer a sealed packet is than the plain one.
pub const SEAL_OVERHEAD: usize = IV_LEN + TAG_LEN;

/// Added to the ASCII type digit of a sealed packet.
pub const SEALED_TYPE_OFFSET: u8 = 5;

/// Shortest key accepted from a key file, after trimming whitespace.
pub const MIN_KEY_LEN: usize = 32;

/// Packets one process may seal: the IV has room for a 48-bit counter.
const MAX_PACKETS: u64 = 1 << 48;

type CtrCore = ctr::CtrCore<Aes256, ctr::flavors::Ctr128BE>;

/// Whether `raw` announces itself as sealed through its type digit. A
/// receiver without a key cannot read such a packet.
pub fn is_sealed(raw: &[u8]) -> bool {
    matches!(raw.first(), Some(b'5'..=b'9'))
}

fn derive(key: &[u8], label: &[u8]) -> io::Result<[u8; 32]> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    mac.update(label);
    Ok(mac.finalize().into_bytes().into())
}

fn ctr_xor(aes: &Aes256, iv: &[u8; IV_LEN], data: &mut [u8]) {
    let core = CtrCore::inner_iv_init(aes.clone(), iv.into());
    StreamCipherCoreWrapper::from_core(core).apply_keystream(data);
}

pub struct PacketAuth {
    /// Key schedule computed once; cloned per packet.
    aes: Aes256,
    /// Keyed once; cloned per packet so the key schedule is not redone.
    mac: Hmac<Sha256>,
    session: [u8; 8],
    counter: AtomicU64,
}

impl PacketAuth {
    pub fn new(key: &[u8]) -> io::Result<Self> {
        if key.len() < MIN_KEY_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("key is {} bytes, need at least {}", key.len(), MIN_KEY_LEN),
            ));
        }
        let enc_key = derive(key, b"data-diode v1 encryption key")?;
        let mac_key = derive(key, b"data-diode v1 authentication key")?;
        let mut session = [0u8; 8];
        fs::File::open("/dev/urandom")?.read_exact(&mut session)?;
        Ok(Self {
            aes: Aes256::new(&enc_key.into()),
            mac: <Hmac<Sha256> as Mac>::new_from_slice(&mac_key)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?,
            session,
            counter: AtomicU64::new(0),
        })
    }

    /// Read the key from `path`. Leading and trailing ASCII whitespace is
    /// ignored so a key written with `echo` or an editor works; everything
    /// else is used verbatim as key bytes. Returns the key and whether the
    /// file is readable by group or others (the caller should warn).
    pub fn from_file(path: &Path) -> io::Result<(Self, bool)> {
        let raw = fs::read(path)?;
        let loose = fs::metadata(path)?.permissions().mode() & 0o077 != 0;
        Ok((Self::new(raw.trim_ascii())?, loose))
    }

    fn next_iv(&self) -> [u8; IV_LEN] {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        // Reusing an IV would reuse keystream. Unreachable in practice
        // (centuries at link speed), but never wrap silently.
        assert!(n < MAX_PACKETS, "packet counter exhausted; restart the sender");
        let mut iv = [0u8; IV_LEN];
        iv[..8].copy_from_slice(&self.session);
        iv[8..14].copy_from_slice(&n.to_be_bytes()[2..]);
        iv
    }

    /// Encrypt and tag `plain` into `out` (replacing its contents). `plain`
    /// must be a packet starting with a type digit `0..=4`.
    pub fn seal_into(&self, plain: &[u8], out: &mut Vec<u8>) {
        debug_assert!(matches!(plain.first(), Some(b'0'..=b'4')));
        out.clear();
        let Some((&pkg_type, rest)) = plain.split_first() else {
            return;
        };
        let iv = self.next_iv();
        out.reserve(plain.len() + SEAL_OVERHEAD);
        out.push(pkg_type + SEALED_TYPE_OFFSET);
        out.extend_from_slice(&iv);
        out.extend_from_slice(rest);
        ctr_xor(&self.aes, &iv, &mut out[1 + IV_LEN..]);
        let mut mac = self.mac.clone();
        mac.update(out);
        let tag = mac.finalize().into_bytes();
        out.extend_from_slice(&tag[..TAG_LEN]);
    }

    /// Verify the tag of `raw` in constant time, then decrypt in place and
    /// return the original packet. `None` if the packet is not sealed or the
    /// tag is wrong; nothing is decrypted in that case.
    pub fn open<'a>(&self, raw: &'a mut [u8]) -> Option<&'a [u8]> {
        if !is_sealed(raw) || raw.len() < 1 + SEAL_OVERHEAD {
            return None;
        }
        let (sealed, tag) = raw.split_at_mut(raw.len() - TAG_LEN);
        let mut mac = self.mac.clone();
        mac.update(sealed);
        mac.verify_truncated_left(tag).ok()?;

        let mut iv = [0u8; IV_LEN];
        iv.copy_from_slice(&sealed[1..1 + IV_LEN]);
        ctr_xor(&self.aes, &iv, &mut sealed[1 + IV_LEN..]);
        // Put the restored type digit directly in front of the plaintext.
        sealed[IV_LEN] = sealed[0] - SEALED_TYPE_OFFSET;
        Some(&sealed[IV_LEN..])
    }
}

/// Set up packet protection for a daemon from its `--key-file` argument.
///
/// No key file configured means encryption and authentication are off (and
/// the log says so). A key file that is configured but cannot be used is
/// fatal: silently running unprotected would defeat the point of
/// configuring it.
pub fn load_auth(key_file: Option<&Path>) -> Option<Arc<PacketAuth>> {
    let Some(path) = key_file else {
        warn!("Packet encryption and authentication disabled (no --key-file given)");
        return None;
    };
    match PacketAuth::from_file(path) {
        Ok((auth, loose)) => {
            if loose {
                warn!(
                    "Key file {} is accessible by group or others; restrict it with chmod 400",
                    path.display()
                );
            }
            info!(
                "Packet encryption and authentication enabled \
                 (AES-256-CTR, HMAC-SHA256, key file {})",
                path.display()
            );
            Some(Arc::new(auth))
        }
        Err(e) => {
            error!("Cannot use key file {}: {}", path.display(), e);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";
    const PLAIN: &[u8] = b"10000000001some header and payload bytes";

    fn sealed(auth: &PacketAuth, plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        auth.seal_into(plain, &mut out);
        out
    }

    #[test]
    fn seal_then_open_roundtrips_across_instances() {
        // Sender and receiver are separate processes with separate sessions.
        let tx = PacketAuth::new(KEY).unwrap();
        let rx = PacketAuth::new(KEY).unwrap();
        let mut pkt = sealed(&tx, PLAIN);
        assert_eq!(pkt.len(), PLAIN.len() + SEAL_OVERHEAD);
        assert_eq!(pkt[0], b'6');
        assert!(is_sealed(&pkt));
        assert!(!is_sealed(PLAIN));
        assert_eq!(rx.open(&mut pkt), Some(PLAIN));
    }

    #[test]
    fn payload_is_not_visible_and_ivs_never_repeat() {
        let auth = PacketAuth::new(KEY).unwrap();
        let a = sealed(&auth, PLAIN);
        let b = sealed(&auth, PLAIN);
        let needle = b"some header and payload";
        assert!(!a.windows(needle.len()).any(|w| w == needle));
        // Same plaintext, different IV, different ciphertext.
        assert_ne!(a[1..1 + IV_LEN], b[1..1 + IV_LEN]);
        assert_ne!(a[1 + IV_LEN..], b[1 + IV_LEN..]);
        // Block-counter bytes start at zero.
        assert_eq!(a[IV_LEN - 1..1 + IV_LEN], [0, 0]);
    }

    #[test]
    fn ctr_matches_nist_sp800_38a_f5_5() {
        let key: [u8; 32] = [
            0x60, 0x3d, 0xeb, 0x10, 0x15, 0xca, 0x71, 0xbe, 0x2b, 0x73, 0xae, 0xf0, 0x85, 0x7d,
            0x77, 0x81, 0x1f, 0x35, 0x2c, 0x07, 0x3b, 0x61, 0x08, 0xd7, 0x2d, 0x98, 0x10, 0xa3,
            0x09, 0x14, 0xdf, 0xf4,
        ];
        let iv: [u8; 16] = [
            0xf0, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd,
            0xfe, 0xff,
        ];
        let mut block: [u8; 16] = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a,
        ];
        ctr_xor(&Aes256::new(&key.into()), &iv, &mut block);
        let want: [u8; 16] = [
            0x60, 0x1e, 0xc3, 0x13, 0x77, 0x57, 0x89, 0xa5, 0xb7, 0xa7, 0xf5, 0x04, 0xbb, 0xf3,
            0xd2, 0x28,
        ];
        assert_eq!(block, want);
    }

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(b"Jefe").unwrap();
        mac.update(b"what do ya want for nothing?");
        let want = [
            0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
            0x75, 0xc7,
        ];
        assert_eq!(mac.finalize().into_bytes()[..16], want);
    }

    #[test]
    fn rejects_tampering_wrong_key_and_unsealed_input() {
        let auth = PacketAuth::new(KEY).unwrap();
        let pkt = sealed(&auth, PLAIN);

        // A flipped bit anywhere (type, IV, ciphertext, tag) is rejected.
        for i in [0, 1, IV_LEN, 1 + IV_LEN, pkt.len() / 2, pkt.len() - 1] {
            let mut bad = pkt.clone();
            bad[i] ^= 1;
            assert!(auth.open(&mut bad).is_none(), "flip at {}", i);
        }

        let other = PacketAuth::new(b"another key that is long enough!!").unwrap();
        assert!(other.open(&mut pkt.clone()).is_none());

        // Plain packet, sealed-looking junk, truncated packet.
        assert!(auth.open(&mut PLAIN.to_vec()).is_none());
        assert!(auth.open(&mut [b'6'; 80].to_vec()).is_none());
        assert!(auth.open(&mut pkt[..SEAL_OVERHEAD].to_vec()).is_none());
    }

    #[test]
    fn rejects_short_keys() {
        assert!(PacketAuth::new(b"only sixteen byt").is_err());
    }
}

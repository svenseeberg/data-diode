//! Following the sender's clock (`--set-clock`).
//!
//! The internal network has no NTP server, so the sender can be started with
//! `--send-time` to transmit TIME beacons while it is idle (see
//! `diode_common::proto::encode_time_packet`). Setting the system clock needs
//! root, but the receiver must not parse network input as root. With
//! `--set-clock` the daemon is therefore started as root and, before it
//! opens anything else, forks a helper that keeps root and does exactly one
//! thing: read target times from a pipe and set the clock. The main process
//! then switches to the `--user` account for the rest of its life. On
//! OpenBSD the helper is also pledged to `stdio settime`, which allows only
//! settimeofday(2) and adjtime(2) for this, not clock_settime(2).
//!
//! Pipe message: the time the clock should show right now, as 8 bytes of
//! big-endian seconds and 4 bytes of big-endian nanoseconds since the Unix
//! epoch.
//!
//! The main process only forwards beacons whose sender time is newer than
//! the last one accepted, so packets replayed on the link cannot turn the
//! clock back while the daemon runs. The first beacon after a restart is
//! accepted as is.

use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use log::{error, info, warn};

const MSG_LEN: usize = 12;

/// Offsets at least this large are stepped at once; smaller ones are slewed
/// with adjtime(2) so the clock never jumps for ordinary drift.
const STEP_THRESHOLD: Duration = Duration::from_secs(1);

/// A beacon before 2025-01-01 means the sender's clock is broken; ignore it.
const EARLIEST_PLAUSIBLE_SECS: u64 = 1_735_689_600;

/// Minimum time between two "rejected beacon" log lines.
const REJECT_LOG_INTERVAL: Duration = Duration::from_secs(600);

fn fatal(msg: String) -> ! {
    error!("{}", msg);
    std::process::exit(1);
}

pub struct User {
    name: CString,
    uid: libc::uid_t,
    gid: libc::gid_t,
}

/// Look up `name` in the password database. Exits if it does not exist or
/// is root. Call while the process is still single-threaded.
pub fn lookup_user(name: &str) -> User {
    let cname = CString::new(name).unwrap_or_else(|_| fatal(format!("Invalid user name {:?}", name)));
    // SAFETY: single-threaded at this point, so the static result of
    // getpwnam cannot be overwritten before it is copied.
    let pw = unsafe { libc::getpwnam(cname.as_ptr()) };
    if pw.is_null() {
        fatal(format!("User {:?} not found", name));
    }
    let (uid, gid) = unsafe { ((*pw).pw_uid, (*pw).pw_gid) };
    if uid == 0 {
        fatal(format!("--user {:?} is root; choose an unprivileged account", name));
    }
    User { name: cname, uid, gid }
}

/// Switch the whole process to `user` for good. Exits on any failure, so the
/// daemon never carries on as root by accident.
pub fn drop_to(user: &User) {
    unsafe {
        if libc::initgroups(user.name.as_ptr(), user.gid) != 0 {
            fatal(format!("initgroups: {}", std::io::Error::last_os_error()));
        }
        if libc::setgid(user.gid) != 0 {
            fatal(format!("setgid({}): {}", user.gid, std::io::Error::last_os_error()));
        }
        if libc::setuid(user.uid) != 0 {
            fatal(format!("setuid({}): {}", user.uid, std::io::Error::last_os_error()));
        }
        if libc::setuid(0) == 0 || libc::geteuid() == 0 {
            fatal("Still able to regain root after dropping privileges".to_string());
        }
    }
    info!("Running as user {}", user.name.to_string_lossy());
}

/// Fork the privileged clock helper. Must be called as root while the
/// process is still single-threaded. Returns the main process's handle; the
/// helper itself never returns from here.
pub fn spawn_helper() -> ClockSync {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        fatal(format!("pipe: {}", std::io::Error::last_os_error()));
    }
    match unsafe { libc::fork() } {
        -1 => fatal(format!("fork: {}", std::io::Error::last_os_error())),
        0 => {
            unsafe { libc::close(fds[1]) };
            // SAFETY: fds[0] is a freshly created pipe end owned only here.
            helper_main(unsafe { File::from_raw_fd(fds[0]) })
        }
        pid => {
            unsafe { libc::close(fds[0]) };
            info!("Clock helper started (pid {})", pid);
            ClockSync {
                // SAFETY: fds[1] is a freshly created pipe end owned only here.
                helper: Some(unsafe { File::from_raw_fd(fds[1]) }),
                helper_pid: pid,
                last_sender_time: None,
                last_reject_log: None,
            }
        }
    }
}

fn helper_main(mut pipe: File) -> ! {
    #[cfg(target_os = "openbsd")]
    {
        let promises = CString::new("stdio settime").unwrap();
        if unsafe { libc::pledge(promises.as_ptr(), std::ptr::null()) } != 0 {
            fatal(format!("clock helper pledge: {}", std::io::Error::last_os_error()));
        }
    }
    let mut msg = [0u8; MSG_LEN];
    // Any read error, including EOF when the main process exits, ends the
    // helper.
    while pipe.read_exact(&mut msg).is_ok() {
        let secs = u64::from_be_bytes(msg[..8].try_into().unwrap());
        let nanos = u32::from_be_bytes(msg[8..].try_into().unwrap());
        if nanos >= 1_000_000_000 {
            continue;
        }
        apply(Duration::new(secs, nanos));
    }
    std::process::exit(0);
}

/// Bring the system clock to `target`: step if the offset is at least
/// [`STEP_THRESHOLD`], otherwise slew.
fn apply(target: Duration) {
    if target.as_secs() < EARLIEST_PLAUSIBLE_SECS {
        warn!("Ignoring implausible sender time {} s since 1970", target.as_secs());
        return;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let offset_ns = target.as_nanos() as i128 - now.as_nanos() as i128;
    if offset_ns.unsigned_abs() >= STEP_THRESHOLD.as_nanos() {
        // settimeofday rather than clock_settime: OpenBSD's "settime" pledge
        // only covers settimeofday, adjtime and adjfreq.
        let tv = libc::timeval {
            tv_sec: target.as_secs() as libc::time_t,
            tv_usec: target.subsec_micros() as libc::suseconds_t,
        };
        if unsafe { libc::settimeofday(&tv, std::ptr::null()) } != 0 {
            error!("Setting the clock failed: {}", std::io::Error::last_os_error());
        } else {
            info!("Clock stepped by {:+.3} s to the sender's time", offset_ns as f64 / 1e9);
        }
        return;
    }
    // adjtime wants 0 <= tv_usec < 1_000_000 (OpenBSD rejects anything else).
    let offset_us = offset_ns / 1000;
    let tv = libc::timeval {
        tv_sec: offset_us.div_euclid(1_000_000) as libc::time_t,
        tv_usec: offset_us.rem_euclid(1_000_000) as libc::suseconds_t,
    };
    if unsafe { libc::adjtime(&tv, std::ptr::null_mut()) } != 0 {
        error!("Slewing the clock failed: {}", std::io::Error::last_os_error());
    }
}

/// The main process's side: vets beacons and passes them to the helper.
pub struct ClockSync {
    helper: Option<File>,
    helper_pid: libc::pid_t,
    last_sender_time: Option<Duration>,
    last_reject_log: Option<Instant>,
}

impl ClockSync {
    /// Handle a TIME beacon stamped `sender_time` that came off the socket
    /// at `arrived`.
    pub fn on_beacon(&mut self, sender_time: Duration, arrived: Instant) {
        let Some(pipe) = self.helper.as_mut() else {
            return;
        };
        if let Some(last) = self.last_sender_time {
            if sender_time <= last {
                if self.last_reject_log.is_none_or(|t| t.elapsed() >= REJECT_LOG_INTERVAL) {
                    warn!(
                        "Ignoring time beacon that is not newer than the last one \
                         ({:.3} s older); replayed packet or sender clock set back",
                        (last - sender_time).as_secs_f64()
                    );
                    self.last_reject_log = Some(Instant::now());
                }
                return;
            }
        }
        self.last_sender_time = Some(sender_time);
        // Account for the time the beacon spent queued in this process.
        let target = sender_time + arrived.elapsed();
        let mut msg = [0u8; MSG_LEN];
        msg[..8].copy_from_slice(&target.as_secs().to_be_bytes());
        msg[8..].copy_from_slice(&target.subsec_nanos().to_be_bytes());
        if let Err(e) = pipe.write_all(&msg) {
            self.helper = None;
            let mut status: libc::c_int = 0;
            let reaped = unsafe { libc::waitpid(self.helper_pid, &mut status, libc::WNOHANG) };
            let how = if reaped == self.helper_pid && libc::WIFSIGNALED(status) {
                format!("killed by signal {}", libc::WTERMSIG(status))
            } else if reaped == self.helper_pid && libc::WIFEXITED(status) {
                format!("exited with status {}", libc::WEXITSTATUS(status))
            } else {
                e.to_string()
            };
            error!("Clock helper is gone ({}); the clock will no longer be set", how);
        }
    }
}

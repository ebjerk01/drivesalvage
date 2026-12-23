// SPDX-License-Identifier: GPL-3.0-or-later
//! Process hardening, applied after the drives are opened and before the
//! first request is read:
//!
//! 1. [`clear_env`]: no environment is trusted (pkexec already passes a
//!    minimal one; under sudo in tests it may not), PATH is fixed. The helper
//!    never executes anything.
//! 2. [`isolate_signals`]: a new session (no controlling terminal, so the
//!    terminal's Ctrl-C, Ctrl-\ and hang-up never reach the helper) and the
//!    usual signals blocked; a thread reports them with `sigwait`, and only
//!    SIGTERM ends the session, after the restore. SIGTERM sets a flag the
//!    session checks before anything else, so a client flooding requests
//!    cannot hold it back. SIGKILL cannot be caught: only root can send it
//!    to the helper.
//! 3. [`drop_capabilities`]: every capability but CAP_SYS_RAWIO is dropped
//!    from the bounding, permitted, effective, inheritable and ambient sets.
//!    The helper keeps uid 0, so files owned by root stay readable through
//!    their owner bits; that is what step 4 closes.
//! 4. [`restrict_filesystem`]: no_new_privs, then Landlock: of the file
//!    system only `/sys` may be read; no file may be written, created or
//!    executed, no device opened, no TCP connection made. The sg nodes were
//!    opened before. A kernel without Landlock (not built in, or not in
//!    the `lsm=` list) makes the helper refuse to start. A kernel older
//!    than Linux 6.10 enforces only part of the ABI v5 ruleset; what it
//!    misses (truncate, TCP, device ioctls, cross-directory renames) the
//!    seccomp filter does not permit in the first place.
//! 5. [`install_seccomp`]: a system call allow-list (I/O on open
//!    descriptors, memory, threads, signals, time; `open`/`openat` only
//!    read-only, without O_CREAT, O_TRUNC, O_APPEND or O_TMPFILE; `sendto`
//!    only without an address, so only on the connected log socket;
//!    `tgkill` only to the helper's own threads), `ioctl` only with SG_IO.
//!    No `socket`, `connect`, `execve`, `sendmsg`, `kill` or any write to
//!    a path. Anything else fails with EPERM, so an unexpected call can
//!    never kill the helper before it has restored the drives.
//!
//! Why root with capabilities dropped and not a switch to the user's uid: the
//! helper must not run as the user (the user could then ptrace it or send it
//! SIGKILL before a restore), and keeping uid 0 with one capability, Landlock
//! and seccomp leaves it less than any unprivileged process can do to files.
//!
//! Provenance: capabilities(7), prctl(2) PR_SET_NO_NEW_PRIVS, landlock(7),
//! seccomp(2), setsid(2), sigwait(3), through the `caps`, `landlock`,
//! `seccompiler` and `nix` crates. Original code.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::SyncSender;
use std::sync::Arc;

use caps::{CapSet, Capability, CapsHashSet};
use nix::sys::signal::{SigSet, Signal};
use seccompiler::BpfProgram;

use crate::session::{deliver_signal, Event};

/// The PATH the helper sets (it never executes anything).
pub const FIXED_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// The SG_IO ioctl request number (Linux UAPI scsi/sg.h).
pub const SG_IO: u64 = 0x2285;

/// Removes every environment variable and sets PATH. Returns the polkit
/// subject's uid from `PKEXEC_UID` (set by pkexec itself), for the log only.
/// Call while the process has one thread.
pub fn clear_env() -> Option<String> {
    let uid = std::env::var("PKEXEC_UID")
        .ok()
        .filter(|u| !u.is_empty() && u.len() <= 10 && u.bytes().all(|b| b.is_ascii_digit()));
    let keys: Vec<_> = std::env::vars_os().map(|(k, _)| k).collect();
    for k in keys {
        std::env::remove_var(k);
    }
    std::env::set_var("PATH", FIXED_PATH);
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
    uid
}

/// Whether the effective uid is 0.
pub fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

fn signals() -> SigSet {
    let mut s = SigSet::empty();
    for sig in [
        Signal::SIGINT,
        Signal::SIGQUIT,
        Signal::SIGHUP,
        Signal::SIGTERM,
        Signal::SIGTSTP,
        Signal::SIGTTIN,
        Signal::SIGTTOU,
        Signal::SIGUSR1,
        Signal::SIGUSR2,
    ] {
        s.add(sig);
    }
    s
}

/// Leaves the terminal's session and blocks the usual signals in this thread
/// (threads started later inherit the mask). Returns whether a new session
/// was started (not when the helper already leads a process group).
pub fn isolate_signals() -> Result<bool, String> {
    let new_session = nix::unistd::setsid().is_ok();
    signals()
        .thread_block()
        .map_err(|e| format!("cannot block signals: {e}"))?;
    Ok(new_session)
}

/// Reports blocked signals ([`deliver_signal`]): SIGTERM through `stop`,
/// which the session checks first, and every signal as an
/// [`Event::Signal`] when the queue has room.
pub fn spawn_signal_thread(
    tx: SyncSender<Event>,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let set = signals();
        while let Ok(sig) = set.wait() {
            deliver_signal(&tx, &stop, sig as i32);
        }
    })
}

/// Drops every capability but CAP_SYS_RAWIO.
pub fn drop_capabilities() -> Result<(), String> {
    let keep: CapsHashSet = [Capability::CAP_SYS_RAWIO].into_iter().collect();
    // The bounding set first: dropping from it needs CAP_SETPCAP.
    for c in caps::all() {
        if c != Capability::CAP_SYS_RAWIO {
            caps::drop(None, CapSet::Bounding, c)
                .map_err(|e| format!("cannot drop {c} from the bounding set: {e}"))?;
        }
    }
    caps::clear(None, CapSet::Ambient).map_err(|e| format!("cannot clear ambient: {e}"))?;
    caps::clear(None, CapSet::Inheritable).map_err(|e| format!("cannot clear inheritable: {e}"))?;
    caps::set(None, CapSet::Effective, &keep).map_err(|e| format!("effective set: {e}"))?;
    caps::set(None, CapSet::Permitted, &keep).map_err(|e| format!("permitted set: {e}"))?;
    let eff = caps::read(None, CapSet::Effective).map_err(|e| format!("read back: {e}"))?;
    if eff != keep {
        return Err(format!("effective capabilities are {eff:?} after the drop"));
    }
    Ok(())
}

/// no_new_privs and Landlock: read-only `/sys`, nothing else. Returns how
/// much the running kernel enforces; an error when it enforces nothing.
pub fn restrict_filesystem() -> Result<String, String> {
    use landlock::{
        path_beneath_rules, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetCreatedAttr,
        RulesetStatus, ABI,
    };
    nix::sys::prctl::set_no_new_privs().map_err(|e| format!("no_new_privs: {e}"))?;
    let abi = ABI::V5;
    let status = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))
        .and_then(|r| r.handle_access(AccessNet::from_all(abi)))
        .and_then(|r| r.create())
        .and_then(|r| {
            r.add_rules(path_beneath_rules(
                ["/sys"],
                AccessFs::ReadFile | AccessFs::ReadDir,
            ))
        })
        .and_then(|r| r.restrict_self())
        .map_err(|e| format!("Landlock: {e}"))?;
    match status.ruleset {
        RulesetStatus::FullyEnforced => Ok("Landlock fully enforced".into()),
        RulesetStatus::PartiallyEnforced => Ok("Landlock enforced for file access (kernel older \
                                                than 6.10: no Landlock for truncate, TCP or \
                                                device ioctls; seccomp refuses those)"
            .into()),
        RulesetStatus::NotEnforced => Err("the kernel does not enforce Landlock (not built in, \
                                           or missing from the lsm= boot parameter), so the \
                                           helper cannot limit its own file access; drive \
                                           settings need drivesalvage to run as root here"
            .into()),
    }
}

/// System calls the helper may make (beyond `ioctl(SG_IO)`).
fn allowed_syscalls() -> Vec<i64> {
    let mut v = vec![
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_close,
        libc::SYS_lseek,
        libc::SYS_newfstatat,
        libc::SYS_fstat,
        libc::SYS_statx,
        libc::SYS_readlinkat,
        libc::SYS_getdents64,
        libc::SYS_fcntl,
        libc::SYS_futex,
        libc::SYS_mmap,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_mprotect,
        libc::SYS_madvise,
        libc::SYS_brk,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigreturn,
        libc::SYS_rt_sigtimedwait,
        libc::SYS_sigaltstack,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_clock_gettime,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        libc::SYS_sched_yield,
        libc::SYS_getrandom,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_rseq,
        libc::SYS_set_robust_list,
        libc::SYS_restart_syscall,
        libc::SYS_ppoll,
    ];
    #[cfg(target_arch = "x86_64")]
    v.extend([
        libc::SYS_stat,
        libc::SYS_lstat,
        libc::SYS_readlink,
        libc::SYS_poll,
    ]);
    v
}

/// Open flags the filter refuses: any access mode but read-only, creating,
/// truncating, appending, an unnamed temporary file.
pub fn refused_open_flags() -> u64 {
    (libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND) as u64
        | (libc::O_TMPFILE & !libc::O_DIRECTORY) as u64
}

/// The system call filter for the process `pid` (EPERM for anything not
/// listed).
pub fn build_filter(pid: u32) -> Result<BpfProgram, String> {
    use seccompiler::{
        SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule, TargetArch,
    };
    let err = |e: seccompiler::BackendError| format!("seccomp: {e}");
    let rule = |arg: u8, len: SeccompCmpArgLen, op: SeccompCmpOp, v: u64| {
        SeccompCondition::new(arg, len, op, v)
            .and_then(|c| SeccompRule::new(vec![c]))
            .map_err(err)
    };
    let arch: TargetArch = std::env::consts::ARCH
        .try_into()
        .map_err(|e| format!("seccomp: {e:?}"))?;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = allowed_syscalls()
        .into_iter()
        .map(|n| (n, vec![]))
        .collect();
    use SeccompCmpArgLen::{Dword, Qword};
    // ioctl(fd, SG_IO, ...) only.
    rules.insert(
        libc::SYS_ioctl,
        vec![rule(1, Dword, SeccompCmpOp::Eq, SG_IO)?],
    );
    // Read-only opens (the sysfs reads of the identity check).
    let read_only = |arg| rule(arg, Dword, SeccompCmpOp::MaskedEq(refused_open_flags()), 0);
    rules.insert(libc::SYS_openat, vec![read_only(2)?]);
    #[cfg(target_arch = "x86_64")]
    rules.insert(libc::SYS_open, vec![read_only(1)?]);
    // Datagrams on a connected socket only (dest_addr NULL): the log.
    rules.insert(libc::SYS_sendto, vec![rule(4, Qword, SeccompCmpOp::Eq, 0)?]);
    // Signals to the helper's own threads only (abort, the runtime).
    rules.insert(
        libc::SYS_tgkill,
        vec![rule(0, Dword, SeccompCmpOp::Eq, u64::from(pid))?],
    );
    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Errno(libc::EPERM as u32),
        SeccompAction::Allow,
        arch,
    )
    .map_err(|e| format!("seccomp: {e}"))?;
    filter.try_into().map_err(|e| format!("seccomp: {e}"))
}

/// Installs the system call filter on every thread of the process.
pub fn install_seccomp() -> Result<(), String> {
    let prog = build_filter(std::process::id())?;
    seccompiler::apply_filter_all_threads(&prog).map_err(|e| format!("seccomp: {e}"))
}

/// `/proc/self/status`, opened before Landlock so the helper can check its
/// own state afterwards without any further file access.
pub struct SelfStatus(File);

/// The hardening state the kernel reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hardening {
    pub no_new_privs: bool,
    /// 2 = filter mode.
    pub seccomp: u8,
    pub cap_eff: u64,
    pub cap_prm: u64,
    pub cap_bnd: u64,
}

impl Hardening {
    /// Exactly CAP_SYS_RAWIO in the effective, permitted and bounding sets,
    /// and no_new_privs set.
    pub fn minimal(&self) -> bool {
        let raw = 1u64 << 17;
        self.no_new_privs && self.cap_eff == raw && self.cap_prm == raw && self.cap_bnd == raw
    }
}

impl SelfStatus {
    pub fn open() -> Result<SelfStatus, String> {
        File::open("/proc/self/status")
            .map(SelfStatus)
            .map_err(|e| format!("/proc/self/status: {e}"))
    }

    /// Reads the current values.
    pub fn read(&mut self) -> Result<Hardening, String> {
        let mut s = String::new();
        self.0
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.0.read_to_string(&mut s))
            .map_err(|e| format!("/proc/self/status: {e}"))?;
        Ok(parse_status(&s))
    }
}

/// The hardening fields of a `/proc/PID/status` text.
pub fn parse_status(s: &str) -> Hardening {
    let field = |k: &str| {
        s.lines()
            .find_map(|l| l.strip_prefix(k))
            .map(str::trim)
            .unwrap_or("")
    };
    let hex = |k: &str| u64::from_str_radix(field(k), 16).unwrap_or(u64::MAX);
    Hardening {
        no_new_privs: field("NoNewPrivs:") == "1",
        seccomp: field("Seccomp:").parse().unwrap_or(0),
        cap_eff: hex("CapEff:"),
        cap_prm: hex("CapPrm:"),
        cap_bnd: hex("CapBnd:"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_fields() {
        let s = "NoNewPrivs:\t1\nSeccomp:\t2\nCapPrm:\t0000000000020000\n\
                 CapEff:\t0000000000020000\nCapBnd:\t0000000000020000\n";
        let h = parse_status(s);
        assert!(h.minimal() && h.seccomp == 2);
        let mut root = h.clone();
        root.cap_eff = 0x1ff_ffff_ffff;
        assert!(!root.minimal());
        assert!(!parse_status("").minimal());
    }

    /// The real filter, installed on one test thread only (a filter without
    /// TSYNC binds the calling thread): read-only opens work, every other
    /// open, an addressed datagram and a socket do not.
    #[test]
    fn the_filter_allows_only_what_the_helper_needs() {
        let _wd = crate::tests::watchdog("the_filter_allows_only_what_the_helper_needs", 60);
        use std::os::unix::net::UnixDatagram;
        let prog = build_filter(std::process::id()).unwrap();
        let dir = std::env::temp_dir().join(format!("ds-helper-seccomp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("existing");
        std::fs::write(&existing, b"x").unwrap();
        let (a, b) = UnixDatagram::pair().unwrap();
        let (d2, e2) = (dir.clone(), existing.clone());
        let t = std::thread::spawn(move || {
            seccompiler::apply_filter(&prog).unwrap();
            let eperm = |r: std::io::Result<File>| {
                r.map(|_| ()).unwrap_err().raw_os_error() == Some(libc::EPERM)
            };
            let mut s = String::new();
            File::open(&e2).unwrap().read_to_string(&mut s).unwrap();
            let mut checks = vec![
                ("read-only open", s == "x"),
                ("create", eperm(File::create(d2.join("new")))),
                (
                    "write",
                    eperm(std::fs::OpenOptions::new().write(true).open(&e2)),
                ),
                (
                    "read-write",
                    eperm(std::fs::OpenOptions::new().read(true).write(true).open(&e2)),
                ),
                (
                    "append",
                    eperm(std::fs::OpenOptions::new().append(true).open(&e2)),
                ),
            ];
            checks.push(("connected send", a.send(b"log").is_ok()));
            checks.push((
                "addressed send",
                a.send_to(b"x", d2.join("sock")).unwrap_err().raw_os_error() == Some(libc::EPERM),
            ));
            checks.push((
                "new socket",
                UnixDatagram::unbound().unwrap_err().raw_os_error() == Some(libc::EPERM),
            ));
            checks
        });
        let checks = t.join().unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(b.recv(&mut buf).unwrap(), 3);
        let _ = std::fs::remove_dir_all(&dir);
        for (what, ok) in checks {
            assert!(ok, "{what}");
        }
    }
}

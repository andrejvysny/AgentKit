//! The Linux half of [`super`]: raw Landlock and seccomp system calls.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;

use super::{ConfineError, ConfinementPolicy, LANDLOCK_MIN_ABI, PathAccess};

// <linux/landlock.h>
const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: libc::c_int = 1;

const FS_EXECUTE: u64 = 1 << 0;
const FS_WRITE_FILE: u64 = 1 << 1;
const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_REMOVE_DIR: u64 = 1 << 4;
const FS_REMOVE_FILE: u64 = 1 << 5;
const FS_MAKE_CHAR: u64 = 1 << 6;
const FS_MAKE_DIR: u64 = 1 << 7;
const FS_MAKE_REG: u64 = 1 << 8;
const FS_MAKE_SOCK: u64 = 1 << 9;
const FS_MAKE_FIFO: u64 = 1 << 10;
const FS_MAKE_BLOCK: u64 = 1 << 11;
const FS_MAKE_SYM: u64 = 1 << 12;
const FS_REFER: u64 = 1 << 13;
const FS_TRUNCATE: u64 = 1 << 14;
const FS_IOCTL_DEV: u64 = 1 << 15;

const NET_BIND_TCP: u64 = 1 << 0;
const NET_CONNECT_TCP: u64 = 1 << 1;

const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;

/// The rights a rule on a regular file (not a directory) may carry.
const FILE_RIGHTS: u64 = FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE | FS_IOCTL_DEV;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The filesystem rights ABI `abi` knows; the ruleset handles all of them,
/// so anything not granted is denied.
fn handled_fs(abi: u32) -> u64 {
    let mut rights = FS_EXECUTE
        | FS_WRITE_FILE
        | FS_READ_FILE
        | FS_READ_DIR
        | FS_REMOVE_DIR
        | FS_REMOVE_FILE
        | FS_MAKE_CHAR
        | FS_MAKE_DIR
        | FS_MAKE_REG
        | FS_MAKE_SOCK
        | FS_MAKE_FIFO
        | FS_MAKE_BLOCK
        | FS_MAKE_SYM;
    if abi >= 2 {
        rights |= FS_REFER;
    }
    if abi >= 3 {
        rights |= FS_TRUNCATE;
    }
    if abi >= 5 {
        rights |= FS_IOCTL_DEV;
    }
    rights
}

/// The rights `access` grants. Device nodes are never created (a
/// root-owned process could otherwise mint a node for the host's disk
/// inside a writable folder) and device ioctls are never granted.
fn rights_for(access: PathAccess) -> u64 {
    let read = FS_READ_FILE | FS_READ_DIR;
    match access {
        PathAccess::Read => read,
        PathAccess::ReadExec => read | FS_EXECUTE,
        PathAccess::ReadWrite => {
            read | FS_EXECUTE
                | FS_WRITE_FILE
                | FS_TRUNCATE
                | FS_REMOVE_DIR
                | FS_REMOVE_FILE
                | FS_MAKE_DIR
                | FS_MAKE_REG
                | FS_MAKE_SOCK
                | FS_MAKE_FIFO
                | FS_MAKE_SYM
                | FS_REFER
        }
        PathAccess::ReadWriteFile => FS_READ_FILE | FS_WRITE_FILE | FS_TRUNCATE,
    }
}

pub(super) fn probe_landlock_abi() -> Option<u32> {
    // SAFETY: the version query takes no attribute pointer (NULL, size 0)
    // and only returns an integer.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    u32::try_from(abi).ok().filter(|abi| *abi > 0)
}

const SECCOMP_GET_ACTION_AVAIL: libc::c_uint = 2;

pub(super) fn probe_seccomp() -> Result<(), ConfineError> {
    let action: u32 = libc::SECCOMP_RET_KILL_PROCESS;
    // SAFETY: `SECCOMP_GET_ACTION_AVAIL` only reads the u32 behind the
    // pointer, a live local.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            SECCOMP_GET_ACTION_AVAIL,
            0u32,
            &action as *const u32,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(ConfineError::SeccompUnavailable {
            source: io::Error::last_os_error(),
        })
    }
}

/// The ruleset descriptor and the seccomp program, built in the parent.
pub(super) struct Prebuilt {
    ruleset: OwnedFd,
    filter: Box<[libc::sock_filter]>,
}

impl Prebuilt {
    pub(super) fn new(policy: &ConfinementPolicy, abi: u32) -> Result<Self, ConfineError> {
        debug_assert!(abi >= LANDLOCK_MIN_ABI);
        let handled = handled_fs(abi);
        let attr = RulesetAttr {
            handled_access_fs: handled,
            handled_access_net: if !policy.network && abi >= 4 {
                NET_BIND_TCP | NET_CONNECT_TCP
            } else {
                0
            },
            scoped: if abi >= 6 {
                SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
            } else {
                0
            },
        };
        // Older kernels read a shorter attribute; pass only what they know.
        let size = match abi {
            0..=3 => 8usize,
            4 | 5 => 16,
            _ => std::mem::size_of::<RulesetAttr>(),
        };
        // SAFETY: `attr` is a live, initialised `landlock_ruleset_attr` of
        // at least `size` bytes.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr as *const RulesetAttr,
                size,
                0u32,
            )
        };
        let fd = i32::try_from(fd)
            .ok()
            .filter(|fd| *fd >= 0)
            .ok_or_else(|| ConfineError::Syscall {
                call: "landlock_create_ruleset",
                source: io::Error::last_os_error(),
            })?;
        // SAFETY: the kernel just returned this descriptor (O_CLOEXEC) and
        // nothing else owns it.
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd) };
        for rule in &policy.rules {
            add_rule(&ruleset, &rule.path, rights_for(rule.access) & handled)?;
        }
        Ok(Self {
            ruleset,
            filter: seccomp_filter(policy.network).into_boxed_slice(),
        })
    }

    /// Runs in the forked child before `exec`: async-signal-safe calls
    /// only, no allocation, no lock.
    pub(super) fn apply(&self) -> io::Result<()> {
        // SAFETY: plain prctl with integer arguments.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor is owned by `self`, alive for the call.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_restrict_self,
                self.ruleset.as_raw_fd(),
                0u32,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let program = libc::sock_fprog {
            len: self.filter.len() as libc::c_ushort,
            filter: self.filter.as_ptr().cast_mut(),
        };
        // SAFETY: `program` points at `self.filter`, alive for the call;
        // the kernel copies the program before returning.
        let rc = unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                &program as *const libc::sock_fprog,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn add_rule(ruleset: &OwnedFd, path: &std::path::Path, access: u64) -> Result<(), ConfineError> {
    let error = |source: io::Error| ConfineError::Rule {
        path: path.to_path_buf(),
        source,
    };
    if access == 0 {
        return Ok(());
    }
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| error(io::Error::from(io::ErrorKind::InvalidInput)))?;
    // SAFETY: `c_path` is a NUL-terminated string alive for the call.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        let source = io::Error::last_os_error();
        return match source.raw_os_error() {
            Some(libc::ENOENT | libc::ENOTDIR) => Ok(()),
            _ => Err(error(source)),
        };
    }
    // SAFETY: `open` just returned this descriptor and nothing else owns it.
    let parent = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: an all-zero `stat` is a valid value for `fstat` to fill.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `parent` is a live descriptor and `stat` a writable local.
    if unsafe { libc::fstat(parent.as_raw_fd(), &mut stat) } != 0 {
        return Err(error(io::Error::last_os_error()));
    }
    let access = if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
        access
    } else {
        access & FILE_RIGHTS
    };
    if access == 0 {
        return Ok(());
    }
    let attr = PathBeneathAttr {
        allowed_access: access,
        parent_fd: parent.as_raw_fd(),
    };
    // SAFETY: `attr` is a live `landlock_path_beneath_attr`; both
    // descriptors are alive for the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const PathBeneathAttr,
            0u32,
        )
    };
    if rc != 0 {
        return Err(error(io::Error::last_os_error()));
    }
    Ok(())
}

// --- seccomp ---------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH_NATIVE: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH_NATIVE: u32 = 0xC000_00B7;
/// x86_64 syscall numbers with this bit set are the x32 ABI.
#[cfg(target_arch = "x86_64")]
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

// `struct seccomp_data` offsets: nr, arch, instruction pointer, args[6].
const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
/// Low 32 bits of `args[index]` (both supported targets are little-endian;
/// the kernel reads `int` and `unsigned int` arguments from the low half).
const fn offset_arg_low(index: u32) -> u32 {
    16 + 8 * index
}

const NETLINK_ROUTE: u32 = 0;

fn stmt(code: u32, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

fn load(offset: u32) -> libc::sock_filter {
    stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset)
}

fn ret(action: u32) -> libc::sock_filter {
    stmt(libc::BPF_RET | libc::BPF_K, action)
}

fn errno(code: i32) -> u32 {
    libc::SECCOMP_RET_ERRNO | (code as u32 & libc::SECCOMP_RET_DATA)
}

/// `if A == k { return action }`.
fn deny_eq(k: u32, action: u32) -> [libc::sock_filter; 2] {
    [
        jump(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, k, 0, 1),
        ret(action),
    ]
}

/// `if A == k { return ALLOW }`.
fn allow_eq(k: u32) -> [libc::sock_filter; 2] {
    deny_eq(k, libc::SECCOMP_RET_ALLOW)
}

fn nr(call: libc::c_long) -> u32 {
    call as u32
}

/// A block entered when `A == nr`; skipped (A unchanged) otherwise. The
/// block must end in a return.
fn on_syscall(call: libc::c_long, block: Vec<libc::sock_filter>) -> Vec<libc::sock_filter> {
    let skip = u8::try_from(block.len()).expect("seccomp block fits a jump");
    let mut out = vec![jump(
        libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
        nr(call),
        0,
        skip,
    )];
    out.extend(block);
    out
}

pub(super) fn seccomp_filter(network: bool) -> Vec<libc::sock_filter> {
    let mut program = vec![
        load(OFFSET_ARCH),
        jump(
            libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
            AUDIT_ARCH_NATIVE,
            1,
            0,
        ),
        ret(libc::SECCOMP_RET_KILL_PROCESS),
        load(OFFSET_NR),
    ];
    #[cfg(target_arch = "x86_64")]
    program.extend([
        jump(
            libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K,
            X32_SYSCALL_BIT,
            0,
            1,
        ),
        ret(errno(libc::ENOSYS)),
    ]);
    for call in [
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
    ] {
        program.extend(deny_eq(nr(call), errno(libc::ENOSYS)));
    }
    let mut socket = vec![load(offset_arg_low(0))];
    if network {
        socket.extend(allow_eq(libc::AF_INET as u32));
        socket.extend(allow_eq(libc::AF_INET6 as u32));
        socket.extend([
            jump(
                libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                libc::AF_NETLINK as u32,
                0,
                3,
            ),
            load(offset_arg_low(2)),
            jump(
                libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                NETLINK_ROUTE,
                0,
                1,
            ),
            ret(libc::SECCOMP_RET_ALLOW),
        ]);
    }
    socket.push(ret(errno(libc::EACCES)));
    program.extend(on_syscall(libc::SYS_socket, socket));
    let mut ioctl = vec![load(offset_arg_low(1))];
    ioctl.extend(deny_eq(libc::TIOCSTI as u32, errno(libc::EPERM)));
    ioctl.extend(deny_eq(libc::TIOCLINUX as u32, errno(libc::EPERM)));
    ioctl.push(ret(libc::SECCOMP_RET_ALLOW));
    program.extend(on_syscall(libc::SYS_ioctl, ioctl));
    program.push(ret(libc::SECCOMP_RET_ALLOW));
    program
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handled_rights_follow_the_abi() {
        assert_eq!(handled_fs(1) & FS_REFER, 0);
        assert_eq!(handled_fs(2) & FS_TRUNCATE, 0);
        assert_ne!(handled_fs(3) & FS_TRUNCATE, 0);
        assert_eq!(handled_fs(4) & FS_IOCTL_DEV, 0);
        assert_ne!(handled_fs(5) & FS_IOCTL_DEV, 0);
    }

    #[test]
    fn writable_grants_never_mint_device_nodes_or_ioctl_devices() {
        let rw = rights_for(PathAccess::ReadWrite);
        assert_eq!(rw & (FS_MAKE_CHAR | FS_MAKE_BLOCK | FS_IOCTL_DEV), 0);
        assert_eq!(rights_for(PathAccess::ReadWriteFile) & !FILE_RIGHTS, 0);
        assert_eq!(rights_for(PathAccess::Read) & FS_EXECUTE, 0);
    }

    #[test]
    fn the_filter_starts_with_the_arch_check_and_ends_allowing() {
        for network in [false, true] {
            let program = seccomp_filter(network);
            assert_eq!(program[0].k, OFFSET_ARCH);
            assert_eq!(program[1].k, AUDIT_ARCH_NATIVE);
            assert_eq!(program[2].k, libc::SECCOMP_RET_KILL_PROCESS);
            assert_eq!(
                program.last().map(|last| last.k),
                Some(libc::SECCOMP_RET_ALLOW)
            );
            assert!(program.len() < 256);
        }
    }
}

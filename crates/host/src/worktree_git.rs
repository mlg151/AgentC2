//! Execution boundary for SSH worktree review. Local tools keep their normal
//! Git setup. An SSH request can read using the host's Git binary, with
//! repository-configured subprocesses and filesystem writes fenced.

use std::{
    env, fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::MetadataExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use linux_raw_sys::landlock::*;
use rustix::fs::{Mode, OFlags, open};

pub(super) struct Sandbox {
    git: PathBuf,
    rules: Arc<OwnedFd>,
    filter: Arc<[libc::sock_filter]>,
}

impl Sandbox {
    pub(super) fn review() -> io::Result<Self> {
        Ok(Self {
            git: system_git()?,
            rules: ruleset(&[])?,
            filter: review_filter()?.into(),
        })
    }

    pub(super) fn provision(&self, writable: &[&Path]) -> io::Result<Self> {
        Ok(Self {
            git: self.git.clone(),
            rules: ruleset(writable)?,
            filter: Arc::clone(&self.filter),
        })
    }

    pub(super) fn command(&self) -> Command {
        let mut command = agentc2_core::host_process::command(&self.git);
        let rules = Arc::clone(&self.rules);
        let filter = Arc::clone(&self.filter);
        let parent = std::process::id() as libc::pid_t;
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "--no-pager",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.allow=never",
                "-c",
                "core.preloadIndex=false",
                "-c",
                "index.threads=1",
                "-c",
                "pack.threads=1",
                "-c",
                "checkout.workers=1",
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
            ]);
        // This closure runs after fork. It uses only raw syscalls, stack
        // values, and the descriptor opened by the parent. The parent-death
        // signal also covers the host watchdog. Seccomp denies every way for
        // this child to create descendants.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                let program = libc::sock_fprog {
                    len: filter.len() as u16,
                    filter: filter.as_ptr().cast_mut(),
                };
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0
                    || libc::syscall(libc::SYS_landlock_restrict_self, rules.as_raw_fd(), 0) < 0
                    || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
    }
}

fn ruleset(writable: &[&Path]) -> io::Result<Arc<OwnedFd>> {
    // ABI 3 includes truncation, which earlier Landlock policies cannot
    // deny even when they deny ordinary write opens.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            0,
            0,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if abi < 3 {
        return Err(io::Error::other(
            "Git review requires Linux Landlock ABI 3 or later",
        ));
    }
    let writes = LANDLOCK_ACCESS_FS_WRITE_FILE
        | LANDLOCK_ACCESS_FS_TRUNCATE
        | LANDLOCK_ACCESS_FS_REMOVE_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_FILE
        | LANDLOCK_ACCESS_FS_MAKE_CHAR
        | LANDLOCK_ACCESS_FS_MAKE_DIR
        | LANDLOCK_ACCESS_FS_MAKE_REG
        | LANDLOCK_ACCESS_FS_MAKE_SOCK
        | LANDLOCK_ACCESS_FS_MAKE_FIFO
        | LANDLOCK_ACCESS_FS_MAKE_BLOCK
        | LANDLOCK_ACCESS_FS_MAKE_SYM
        | LANDLOCK_ACCESS_FS_REFER;
    // Only the first attribute field is needed. Its size is supported by
    // every ABI that admits the flags above.
    let access = u64::from(writes);
    let raw = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &access,
            size_of::<u64>(),
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // The syscall returned a new owned ruleset descriptor.
    let rules = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    allow(
        &rules,
        Path::new("/dev/null"),
        LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_TRUNCATE,
    )?;
    for path in writable {
        let rights = LANDLOCK_ACCESS_FS_WRITE_FILE
            | LANDLOCK_ACCESS_FS_TRUNCATE
            | LANDLOCK_ACCESS_FS_MAKE_DIR
            | LANDLOCK_ACCESS_FS_MAKE_REG
            | LANDLOCK_ACCESS_FS_MAKE_SYM
            | LANDLOCK_ACCESS_FS_REMOVE_FILE
            | LANDLOCK_ACCESS_FS_REMOVE_DIR
            | LANDLOCK_ACCESS_FS_REFER;
        allow(&rules, path, rights)?;
    }
    Ok(Arc::new(rules))
}

fn review_filter() -> io::Result<Vec<libc::sock_filter>> {
    use libc::{
        BPF_ABS, BPF_JEQ, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_RET, BPF_W, SECCOMP_RET_ALLOW,
        SECCOMP_RET_ERRNO, SECCOMP_RET_KILL_PROCESS,
    };
    use linux_raw_sys::ptrace::{AUDIT_ARCH_AARCH64, AUDIT_ARCH_X86_64};

    let arch = match env::consts::ARCH {
        "x86_64" => AUDIT_ARCH_X86_64,
        "aarch64" => AUDIT_ARCH_AARCH64,
        _ => {
            return Err(io::Error::other(
                "SSH Git isolation is unavailable on this architecture",
            ));
        }
    };
    let op = |code, k, jt, jf| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let deny = SECCOMP_RET_ERRNO | libc::EPERM as u32;
    let mut filter = vec![
        // seccomp_data starts with the syscall number and audit architecture.
        op(BPF_LD | BPF_W | BPF_ABS, 4, 0, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, arch, 1, 0),
        op(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS, 0, 0),
        op(BPF_LD | BPF_W | BPF_ABS, 0, 0, 0),
        // x32 shares x86-64's audit architecture and uses different numbers.
        op(BPF_JMP | BPF_JSET | BPF_K, 1 << 30, 0, 1),
        op(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS, 0, 0),
    ];
    // These review operations are Git builtins. They need no new processes,
    // threads, or sockets. A configured driver cannot start a child process.
    let disallowed = [
        libc::SYS_clone,
        libc::SYS_clone3,
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_io_uring_setup,
    ];
    #[cfg(target_arch = "x86_64")]
    let disallowed = disallowed
        .into_iter()
        .chain([libc::SYS_fork, libc::SYS_vfork]);
    for syscall in disallowed {
        filter.push(op(BPF_JMP | BPF_JEQ | BPF_K, syscall as u32, 0, 1));
        filter.push(op(BPF_RET | BPF_K, deny, 0, 0));
    }
    filter.push(op(BPF_RET | BPF_K, SECCOMP_RET_ALLOW, 0, 0));
    Ok(filter)
}

fn system_git() -> io::Result<PathBuf> {
    let system_owned = |entry: &Path| {
        fs::metadata(entry)
            .is_ok_and(|metadata| metadata.uid() == 0 && metadata.mode() & 0o022 == 0)
    };
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path)
        .filter(|directory| directory.is_absolute() && directory.ancestors().all(&system_owned))
        .filter_map(|directory| directory.join("git").canonicalize().ok())
        .find(|path| {
            path.metadata()
                .is_ok_and(|file| file.is_file() && file.mode() & 0o111 != 0)
                && path.ancestors().all(&system_owned)
        })
        .ok_or_else(|| {
            io::Error::other("A system-owned Git executable is required for SSH worktree review")
        })
}

fn allow(rules: &OwnedFd, path: &Path, rights: u32) -> io::Result<()> {
    let file = open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())?;
    let attr = landlock_path_beneath_attr {
        allowed_access: u64::from(rights),
        parent_fd: file.as_raw_fd(),
    };
    // Landlock copies the kernel attribute during the call. Both descriptors
    // stay open until the rule has been installed.
    let result = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            rules.as_raw_fd(),
            landlock_rule_type::LANDLOCK_RULE_PATH_BENEATH as u32,
            &attr,
            0,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

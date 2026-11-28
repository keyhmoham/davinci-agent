//! The container's init (PID 1), built in: in place of tini.
//!
//! Every secret the engine has (API keys, `DFAE_API_TOKEN`, `DFAE_MCPC_BROKER_TOKEN`) comes in through the environment, and the agent's
//! commands run as the same user as the engine. The engine makes itself non-dumpable so that its `/proc/<pid>/environ` and memory
//! belong to root, but an ordinary init such as tini runs as that same user, keeps a copy of the whole environment and stays dumpable:
//! `cat /proc/1/environ` from any shell command handed out every key.
//!
//! So when `dfae-server` finds itself PID 1 it makes itself non-dumpable first, then forks. The parent stays PID 1 and does what tini
//! did, reaping orphaned processes and passing signals on. The child goes on to be the engine (or the broker). A fork does not reset
//! the dumpable flag the way `execve` would, so the child keeps it too.

/// Run before anything else in `main`, and before any thread exists (no async runtime yet): `fork` in a threaded process is unsafe.
/// When this process is not PID 1 it does nothing. When it is, it returns only in the child, and the parent exits with the child.
#[cfg(target_os = "linux")]
pub fn become_init() {
    if std::process::id() != 1 {
        return;
    }
    // SAFETY: plain syscalls, made while this process has a single thread.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        let child = libc::fork();
        if child < 0 {
            // without a fork there is no reaper, but the engine still runs (and is non-dumpable)
            return;
        }
        if child == 0 {
            return;
        }
        supervise(child)
    }
}

#[cfg(not(target_os = "linux"))]
pub fn become_init() {}

/// PID 1's work: pass on the signals a container gets, reap every child, and exit as the engine did.
#[cfg(target_os = "linux")]
unsafe fn supervise(child: libc::pid_t) -> ! {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut set);
        // the signals that must stay synchronous are not ours to wait for
        for s in [libc::SIGFPE, libc::SIGILL, libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT, libc::SIGTRAP, libc::SIGSYS, libc::SIGTTIN, libc::SIGTTOU] {
            libc::sigdelset(&mut set, s);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        loop {
            // a child may have exited before the signals were blocked: reap first, then wait
            reap(child);
            let mut sig: libc::c_int = 0;
            if libc::sigwait(&set, &mut sig) != 0 {
                continue;
            }
            if sig != libc::SIGCHLD {
                libc::kill(child, sig);
            }
        }
    }
}

/// Reap whatever has exited; when the engine has, exit the same way (a signal becomes 128 + its number, as a shell reports it).
#[cfg(target_os = "linux")]
unsafe fn reap(child: libc::pid_t) {
    unsafe {
        loop {
            let mut status: libc::c_int = 0;
            let pid = libc::waitpid(-1, &mut status, libc::WNOHANG);
            if pid <= 0 {
                return;
            }
            if pid == child {
                let code = if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else if libc::WIFSIGNALED(status) {
                    128 + libc::WTERMSIG(status)
                } else {
                    1
                };
                libc::_exit(code);
            }
        }
    }
}

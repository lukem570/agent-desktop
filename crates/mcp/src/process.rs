//! Starting and stopping groups of processes.

use std::{
    os::unix::process::CommandExt,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

use rustix::process::{Pid, Signal, kill_process_group, setsid, test_kill_process_group};

const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Makes the command start in a process group of its own, without access to the
/// terminal of this server.
pub fn detach(command: &mut Command) {
    // SAFETY: `setsid` is safe to call between fork and exec.
    unsafe {
        command.pre_exec(|| Ok(setsid().map(drop)?));
    }
}

/// Signals a child started with [`detach`] and all processes in its group.
pub fn signal_group(child: &Child, signal: Signal) {
    // An error means that the whole group has already exited.
    let _ = kill_process_group(Pid::from_child(child), signal);
}

/// Asks the group to exit, and kills what is left of it after a timeout.
pub fn stop_group(child: &mut Child) {
    signal_group(child, Signal::TERM);
    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        // Reap the child. Until then it counts as a member of its group.
        let _ = child.try_wait();
        if test_kill_process_group(Pid::from_child(child)).is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    signal_group(child, Signal::KILL);
    let _ = child.wait();
}

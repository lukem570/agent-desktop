//! Letting several `bwrap` sandboxes use the same process ids.

use std::{
    fs::File,
    io::Read,
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    process::Command,
};

use anyhow::{Context, Result};
use rustix::io::{FdFlags, fcntl_setfd};

/// From `linux/nsfs.h`. Returns the user namespace that owns a namespace.
const NS_GET_USERNS: libc::Ioctl = 0xb701;

/// The namespaces of a running sandbox.
pub struct Namespaces {
    pid: OwnedFd,
    /// The user namespace in which `bwrap` prepares the sandbox.
    owner: OwnedFd,
    /// The user namespace of the programs in the sandbox.
    user: OwnedFd,
}

impl Namespaces {
    /// Reads what `bwrap` writes to its `--info-fd`.
    pub fn of_sandbox(info: &mut impl Read) -> Result<Self> {
        let mut text = String::new();
        info.read_to_string(&mut text)?;
        let pid: String = text
            .split_once("\"child-pid\":")
            .context("bwrap did not start")?
            .1
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        let open = |name: &str| -> Result<OwnedFd> {
            let path = format!("/proc/{pid}/ns/{name}");
            Ok(File::open(&path).with_context(|| format!("could not open {path}"))?.into())
        };
        let pid = open("pid")?;
        // SAFETY: the call takes no argument, and returns a new descriptor or -1.
        let owner = unsafe { libc::ioctl(pid.as_raw_fd(), NS_GET_USERNS) };
        if owner < 0 {
            return Err(std::io::Error::last_os_error())
                .context("could not find the owner of the process namespace");
        }
        // SAFETY: nothing else owns the new descriptor.
        let owner = unsafe { OwnedFd::from_raw_fd(owner) };
        // `ioctl` does not set the flag that keeps it from other programs.
        fcntl_setfd(&owner, FdFlags::CLOEXEC)?;
        Ok(Self { pid, owner, user: open("user")? })
    }

    /// Makes a `bwrap` command start its program in these namespaces.
    pub fn join(&self, bwrap: &mut Command) {
        let options =
            [("--pidns", &self.pid), ("--userns", &self.owner), ("--userns2", &self.user)];
        for (option, fd) in options {
            bwrap.arg(option).arg(fd.as_raw_fd().to_string());
        }
        inherit(bwrap, &options.map(|(_, fd)| fd.as_raw_fd()));
    }
}

/// Passes descriptors on to the program. They must stay open until it has started.
pub fn inherit(command: &mut Command, fds: &[RawFd]) {
    let fds = fds.to_vec();
    // SAFETY: `fcntl` is safe to call between fork and exec.
    unsafe {
        command.pre_exec(move || {
            for fd in &fds {
                fcntl_setfd(BorrowedFd::borrow_raw(*fd), FdFlags::empty())?;
            }
            Ok(())
        });
    }
}

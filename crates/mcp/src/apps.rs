//! Starting, stopping and reading the output of apps.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io::Read,
    path::Path,
    process::{Child, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use rustix::process::{Pid, Signal, test_kill_process_group};

use crate::{
    process::{signal_group, stop_group},
    session::Session,
};

/// Only the most recent output of each app is kept.
const OUTPUT_LIMIT: usize = 64 * 1024;
/// How long to wait for the last output of an app that exited.
const LAST_OUTPUT_TIMEOUT: Duration = Duration::from_millis(100);

type Output = Arc<Mutex<VecDeque<u8>>>;

struct App {
    command: String,
    child: Child,
    output: Output,
    /// The threads that fill `output`.
    readers: [JoinHandle<()>; 2],
    /// Whether the agent was told that the app exited.
    exit_reported: bool,
}

/// The apps started by this server. Dropping it stops them all.
#[derive(Default)]
pub struct Apps {
    apps: BTreeMap<u32, App>,
}

impl Apps {
    /// Starts an app in `session` and returns its process id.
    pub fn launch(
        &mut self,
        session: &Session,
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        env: &HashMap<String, String>,
    ) -> Result<u32> {
        let mut command = session.command(program, args, cwd.map(Path::new), env)?;
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().with_context(|| format!("could not start {program:?}"))?;

        let output = Output::default();
        let readers = [
            collect(child.stdout.take().unwrap(), output.clone()),
            collect(child.stderr.take().unwrap(), output.clone()),
        ];
        let pid = child.id();
        let command = [&[program.to_owned()], args].concat().join(" ");
        self.apps.insert(pid, App { command, child, output, readers, exit_reported: false });
        Ok(pid)
    }

    /// One line per app, with its process id, state and command.
    pub fn list(&mut self) -> Result<String> {
        let mut lines = Vec::new();
        for (pid, app) in &mut self.apps {
            lines.push(format!("pid={pid} {} command={:?}", app.status()?, app.command));
        }
        Ok(if lines.is_empty() { "no apps were started".into() } else { lines.join("\n") })
    }

    /// The state of an app and its most recent stdout and stderr.
    pub fn output(&mut self, pid: u32) -> Result<String> {
        let app = self.get(pid)?;
        app.status_and_output()
    }

    pub fn has_exited(&mut self, pid: u32) -> Result<bool> {
        Ok(self.get(pid)?.child.try_wait()?.is_some())
    }

    /// An app that has exited, with its status and output. Returns each app once, and
    /// none that `list` or `output` already showed as exited.
    pub fn new_exit(&mut self) -> Result<Option<String>> {
        for (pid, app) in &mut self.apps {
            if !app.exit_reported && app.is_gone()? {
                let status = app.status_and_output()?;
                return Ok(Some(format!("pid={pid} command={:?} {status}", app.command)));
            }
        }
        Ok(None)
    }

    pub fn stop(&mut self, pid: u32) -> Result<()> {
        stop_group(&mut self.get(pid)?.child);
        self.apps.remove(&pid);
        Ok(())
    }

    pub fn stop_all(&mut self) {
        // Signal all apps first, so that they shut down at the same time.
        for app in self.apps.values() {
            signal_group(&app.child, Signal::TERM);
        }
        for app in self.apps.values_mut() {
            stop_group(&mut app.child);
        }
        self.apps.clear();
    }

    fn get(&mut self, pid: u32) -> Result<&mut App> {
        self.apps.get_mut(&pid).with_context(|| format!("no app with pid {pid} was started here"))
    }
}

impl Drop for Apps {
    fn drop(&mut self) {
        self.stop_all();
    }
}

impl App {
    fn status(&mut self) -> Result<String> {
        Ok(match self.child.try_wait()? {
            None => "running".into(),
            Some(status) => {
                self.exit_reported = true;
                format!("exited ({status})")
            }
        })
    }

    fn status_and_output(&mut self) -> Result<String> {
        if self.child.try_wait()?.is_some() {
            // A child process that still runs can keep the pipes open, so do not wait long.
            let deadline = Instant::now() + LAST_OUTPUT_TIMEOUT;
            while self.readers.iter().any(|r| !r.is_finished()) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
        }
        let status = self.status()?;
        let output: Vec<u8> = self.output.lock().unwrap().iter().copied().collect();
        Ok(format!("{status}\n{}", String::from_utf8_lossy(&output)))
    }

    /// Whether the app and its child processes have exited. Some programs only start
    /// the real app and exit.
    fn is_gone(&mut self) -> Result<bool> {
        let has_exited = self.child.try_wait()?.is_some();
        Ok(has_exited && test_kill_process_group(Pid::from_child(&self.child)).is_err())
    }
}

fn collect(mut source: impl Read + Send + 'static, output: Output) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count @ 1..) = source.read(&mut buffer) {
            let mut output = output.lock().unwrap();
            output.extend(&buffer[..count]);
            let excess = output.len().saturating_sub(OUTPUT_LIMIT);
            output.drain(..excess);
        }
    })
}

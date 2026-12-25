//! A desktop session for apps that is separate from the user's own session.

use std::{
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Write},
    os::fd::AsRawFd,
    os::unix::{
        fs::{MetadataExt, symlink},
        net::UnixStream,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{FlockOperation, flock},
    process::{Signal, getuid, set_parent_process_death_signal},
};

use crate::{
    namespaces::{self, Namespaces},
    process::{detach, stop_group},
    widgets::{self, Accessibility},
};

const BUS_TIMEOUT: Duration = Duration::from_secs(5);
const DCONF_TIMEOUT: Duration = Duration::from_secs(3);
/// Names of the private directories start with these.
const RUNTIME_PREFIX: &str = "agent-desktop-";
const SETTINGS_PREFIX: &str = "agent-desktop-settings-";
/// A file in each private directory. The server keeps it locked while it runs.
const LOCK: &str = "lock";
const WAYLAND_SOCKET: &str = "wayland-0";

/// Variables that lead to the user's own session.
const REMOVED: [&str; 12] = [
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_SOCKET",
    "XDG_ACTIVATION_TOKEN",
    "DESKTOP_STARTUP_ID",
    "SESSION_MANAGER",
    "DBUS_STARTER_ADDRESS",
    "DBUS_STARTER_BUS_TYPE",
    "AT_SPI_BUS_ADDRESS",
    "PULSE_RUNTIME_PATH",
    "PIPEWIRE_RUNTIME_DIR",
    // Makes KDE apps register with the user's systemd.
    "KDE_APPLICATIONS_AS_SCOPE",
];

/// Variables that make toolkits prefer Wayland to X11.
const TOOLKITS: [(&str, &str); 6] = [
    ("XDG_SESSION_TYPE", "wayland"),
    ("GDK_BACKEND", "wayland,x11"),
    ("QT_QPA_PLATFORM", "wayland;xcb"),
    ("SDL_VIDEODRIVER", "wayland,x11"),
    ("MOZ_ENABLE_WAYLAND", "1"),
    ("ELECTRON_OZONE_PLATFORM_HINT", "wayland"),
];

/// Files and directories in the user's config directory that set the look of apps.
const THEME: [&str; 9] = [
    "kdeglobals",
    "breezerc",
    "gtk-3.0",
    "gtk-4.0",
    "qt5ct",
    "qt6ct",
    "Kvantum",
    "fontconfig",
    "Trolltech.conf",
];

/// Where GNOME stores the look of apps in dconf, and the keys that set it.
const DCONF_PATH: &str = "/org/gnome/desktop/interface/";
const DCONF_KEYS: [&str; 14] = [
    "accent-color",
    "color-scheme",
    "cursor-size",
    "cursor-theme",
    "document-font-name",
    "enable-animations",
    "font-antialiasing",
    "font-hinting",
    "font-name",
    "font-rgba-order",
    "gtk-theme",
    "icon-theme",
    "monospace-font-name",
    "text-scaling-factor",
];

/// Variables that make toolkits publish their widgets without a screen reader.
const ACCESSIBILITY: [(&str, &str); 2] = [
    ("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1"),
    // Firefox.
    ("GNOME_ACCESSIBILITY", "1"),
];

/// Variables for systems without the accessibility services. Without these, GTK
/// fills the output of apps with errors.
const NO_ACCESSIBILITY: [(&str, &str); 2] = [("GTK_A11Y", "none"), ("NO_AT_BRIDGE", "1")];

/// Makes notifications fail at once. The services that desktops install for this
/// name can wait for a desktop shell that never starts, and block the app.
const NOTIFICATION_SERVICE: &str =
    "[D-BUS Service]\nName=org.freedesktop.Notifications\nExec=/bin/false\n";

/// An ALSA configuration in which the default device discards all sound.
const ALSA_CONFIG: &str = "pcm.!default { type null }\nctl.!default { type null }\n";

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Use temporary config, data, state and cache directories. `sandbox` implies this.
    pub temp_settings: bool,
    /// Run everything in `bwrap`, with read-only files and no network.
    pub sandbox: bool,
    /// Directories that sandboxed apps can write to.
    pub allow_write: Vec<PathBuf>,
    pub allow_network: bool,
    /// Whether sandboxed apps can use the GPU.
    pub allow_gpu: bool,
}

/// Private directories and a private D-Bus daemon. Dropping it deletes and stops them.
pub struct Session {
    options: Options,
    runtime_dir: PathBuf,
    settings_dir: Option<PathBuf>,
    accessibility: bool,
    bus: Option<Child>,
    /// Those of the D-Bus daemon in the sandbox. Apps join them, as portals identify an
    /// app by its process id.
    namespaces: Option<Namespaces>,
    /// Shows other servers that the private directories are in use.
    locks: Vec<File>,
    x11_display: Option<u32>,
}

impl Session {
    pub fn create(mut options: Options) -> Result<Self> {
        ensure!(
            options.sandbox
                || (options.allow_write.is_empty() && !options.allow_network && !options.allow_gpu),
            "--allow-write, --allow-network and --allow-gpu need --sandbox"
        );
        options.temp_settings |= options.sandbox;
        for path in &mut options.allow_write {
            *path =
                path.canonicalize().with_context(|| format!("cannot use {}", path.display()))?;
            ensure!(path.is_dir(), "{} is not a directory", path.display());
        }

        let parent = env::var_os("XDG_RUNTIME_DIR").map_or_else(env::temp_dir, PathBuf::from);
        remove_leftovers(&parent, RUNTIME_PREFIX);
        remove_leftovers(&env::temp_dir(), SETTINGS_PREFIX);
        let runtime_dir = tempfile::Builder::new()
            .prefix(RUNTIME_PREFIX)
            .tempdir_in(&parent)
            .with_context(|| format!("could not create a directory in {}", parent.display()))?
            // `close` deletes it, with care for mounts inside it.
            .keep();
        let mut session = Self {
            options,
            runtime_dir,
            settings_dir: None,
            accessibility: false,
            bus: None,
            namespaces: None,
            x11_display: None,
            locks: Vec::new(),
        };
        session.locks.push(lock_dir(&session.runtime_dir)?);
        fs::write(session.alsa_config(), ALSA_CONFIG)?;
        // The D-Bus daemon prefers services in this directory to the installed ones.
        let services = session.runtime_dir.join("dbus-1/services");
        fs::create_dir_all(&services)?;
        fs::write(services.join("org.freedesktop.Notifications.service"), NOTIFICATION_SERVICE)?;
        if let Some(launcher) = accessibility_launcher() {
            fs::write(services.join(ACCESSIBILITY_SERVICE), accessibility_service(&launcher))?;
            session.accessibility = true;
        } else {
            tracing::warn!("{ACCESSIBILITY_SERVICE} is not installed; accessibility is off");
        }
        if session.options.temp_settings {
            let dir = tempfile::Builder::new().prefix(SETTINGS_PREFIX).tempdir()?.keep();
            session.settings_dir = Some(dir.clone());
            session.locks.push(lock_dir(&dir)?);
            for (_, name) in SETTINGS {
                fs::create_dir(dir.join(name))?;
            }
            if let Some(config) = user_dir("XDG_CONFIG_HOME", ".config") {
                copy_theme(&config, &dir.join("config"));
            }
            // Fontconfig finds a user's fonts only through XDG_DATA_HOME.
            if let Some(fonts) = user_dir("XDG_DATA_HOME", ".local/share").map(|d| d.join("fonts"))
                && fonts.is_dir()
            {
                symlink(fonts, dir.join("data/fonts"))?;
            }
        }
        Ok(session)
    }

    /// Where the compositor for this session has to listen.
    pub fn wayland_socket(&self) -> PathBuf {
        self.runtime_dir.join(WAYLAND_SOCKET)
    }

    /// Connects to the widgets of the apps in this session.
    pub fn accessibility(&self) -> Result<Accessibility> {
        ensure!(self.accessibility, "the at-spi2-core package is not installed");
        Accessibility::connect(&self.bus_socket())
    }

    /// Whether process ids on the D-Bus session are those that this server sees.
    pub fn shares_process_ids(&self) -> bool {
        !self.options.sandbox
    }

    fn bus_socket(&self) -> PathBuf {
        self.runtime_dir.join("bus")
    }

    fn alsa_config(&self) -> PathBuf {
        self.runtime_dir.join("asound.conf")
    }

    /// Tells an agent what apps in this session can reach.
    pub fn describe(&self) -> String {
        let settings = if self.options.temp_settings {
            "Apps use temporary settings, which are deleted when this server stops."
        } else {
            "Apps use the user's real settings and files."
        };
        if !self.options.sandbox {
            return settings.into();
        }
        let network = if self.options.allow_network { "network access" } else { "no network" };
        let mut writable = vec!["/tmp (private to each app)".to_owned()];
        writable.extend(self.options.allow_write.iter().map(|path| path.display().to_string()));
        format!(
            "{settings} Apps run in a sandbox with {network}. Besides their settings, they can \
             write only to: {}.",
            writable.join(", ")
        )
    }

    /// Starts the D-Bus daemon. The services it starts run in this session too, so
    /// it needs the compositor to be running.
    pub fn start_bus(&mut self, x11_display: Option<u32>) -> Result<()> {
        self.x11_display = x11_display;
        let args = ["--session", "--nofork", "--nopidfile"].map(String::from);
        let address = format!("--address=unix:path={}", self.bus_socket().display());
        let args = [&args[..], &[address]].concat();
        let (mut info, info_writer) = io::pipe()?;
        let mut command =
            self.command_with("dbus-daemon", &args, Path::new("/"), &HashMap::new(), |bwrap| {
                bwrap.args(["--unshare-pid", "--info-fd"]).arg(info_writer.as_raw_fd().to_string());
                namespaces::inherit(bwrap, &[info_writer.as_raw_fd()]);
            })?;
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // SAFETY: `prctl` is safe to call between fork and exec.
        unsafe {
            command.pre_exec(|| Ok(set_parent_process_death_signal(Some(Signal::TERM))?));
        }
        let program = command.get_program().to_owned();
        let bus = command.spawn().with_context(|| format!("could not start {program:?}"))?;
        let bus = self.bus.insert(bus);
        drop(info_writer);
        let socket = self.runtime_dir.join("bus");
        let deadline = Instant::now() + BUS_TIMEOUT;
        while UnixStream::connect(&socket).is_err() {
            if let Some(status) = bus.try_wait()? {
                bail!("the D-Bus daemon stopped during startup ({status})");
            }
            ensure!(Instant::now() < deadline, "the D-Bus daemon did not start in time");
            thread::sleep(Duration::from_millis(5));
        }
        // `bwrap` creates the last namespace after it writes the information, so do this
        // only once the daemon runs.
        if self.options.sandbox {
            match Namespaces::of_sandbox(&mut info) {
                Ok(namespaces) => self.namespaces = Some(namespaces),
                Err(error) => tracing::warn!("portals will refuse sandboxed apps: {error:#}"),
            }
        }
        if self.accessibility
            && let Err(error) = widgets::announce(&self.bus_socket())
        {
            tracing::warn!("some apps will not publish their widgets: {error:#}");
        }
        if self.settings_dir.is_some()
            && let Some(theme) = read_dconf_theme(None)
            && let Err(error) = self.write_dconf(&theme)
        {
            tracing::warn!("could not copy the GNOME theme settings: {error:#}");
        }
        Ok(())
    }

    /// Changes the temporary dconf settings. `text` has the format of `dconf dump`.
    fn write_dconf(&self, text: &str) -> Result<()> {
        let args = ["load", DCONF_PATH].map(String::from);
        let mut command = self.command("dconf", &args, Some(Path::new("/")), &HashMap::new())?;
        command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = command.spawn()?;
        // The text is shorter than the buffer of a pipe, so this does not block.
        let written = child.stdin.take().unwrap().write_all(text.as_bytes());
        let deadline = Instant::now() + DCONF_TIMEOUT;
        while child.try_wait()?.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let status = child.try_wait()?;
        stop_group(&mut child);
        written?;
        ensure!(status.is_some_and(|status| status.success()), "dconf failed or did not end");
        Ok(())
    }

    /// A command that runs `program` inside this session.
    pub fn command(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        env: &HashMap<String, String>,
    ) -> Result<Command> {
        self.command_with(program, args, cwd.unwrap_or(Path::new(".")), env, |bwrap| {
            if let Some(namespaces) = &self.namespaces {
                namespaces.join(bwrap);
            } else {
                bwrap.arg("--unshare-pid");
            }
        })
    }

    /// `sandbox` adds options to the `bwrap` command, if one is used.
    fn command_with(
        &self,
        program: &str,
        args: &[String],
        cwd: &Path,
        env: &HashMap<String, String>,
        sandbox: impl FnOnce(&mut Command),
    ) -> Result<Command> {
        let cwd = cwd
            .canonicalize()
            .with_context(|| format!("cannot use directory {}", cwd.display()))?;

        let mut command = if self.options.sandbox {
            let mut command = Command::new("bwrap");
            command.args(self.sandbox_args(&cwd));
            sandbox(&mut command);
            command.arg("--").arg(program);
            command
        } else {
            Command::new(program)
        };
        command.args(args).current_dir(&cwd);
        // `env` can replace the settings directories and the choice of Wayland or X11, but
        // not what isolates the session.
        if let Some(dir) = &self.settings_dir {
            command.envs(SETTINGS.map(|(variable, name)| (variable, dir.join(name))));
            command.env("XDG_DATA_DIRS", data_dirs());
        }
        if self.accessibility {
            command.envs(ACCESSIBILITY);
        } else {
            command.envs(NO_ACCESSIBILITY);
        }
        command.envs(TOOLKITS).envs(env);
        if self.options.sandbox {
            command.env("TMPDIR", "/tmp");
        }
        let no_audio = self.runtime_dir.join("no-audio");
        let unix = |prefix: &str, path: &Path| {
            let mut address = OsString::from(prefix);
            address.push(path);
            address
        };
        command
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("WAYLAND_DISPLAY", WAYLAND_SOCKET)
            .env("DBUS_SESSION_BUS_ADDRESS", unix("unix:path=", &self.bus_socket()))
            // These sockets do not exist, so audio libraries find no server.
            .env("PULSE_SERVER", unix("unix:", &no_audio))
            .env("PIPEWIRE_REMOTE", &no_audio)
            .env("JACK_NO_START_SERVER", "1")
            .env("ALSA_CONFIG_PATH", self.alsa_config());
        for name in REMOVED {
            command.env_remove(name);
        }
        if let Some(display) = self.x11_display {
            command.env("DISPLAY", format!(":{display}"));
        }
        detach(&mut command);
        Ok(command)
    }

    fn sandbox_args(&self, cwd: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = Vec::new();
        let mut add = |words: &[&OsStr]| args.extend(words.iter().map(|word| (*word).to_owned()));
        let bind = |kind: &'static str, path: &Path| {
            [kind.into(), path.as_os_str().to_owned(), path.as_os_str().to_owned()]
        };

        // Later mounts cover earlier ones.
        add(&["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"].map(OsStr::new));
        // /run holds the sockets of system services and of the user's session.
        for dir in ["/tmp", "/var/tmp", "/run"] {
            add(&["--tmpfs", dir].map(OsStr::new));
        }
        // With AppArmor, D-Bus daemons stop if they cannot write here. They ignore
        // AppArmor if its files are missing.
        if Path::new(APPARMOR).is_dir() {
            add(&["--tmpfs", APPARMOR].map(OsStr::new));
        }
        // The DNS configuration, and the system libraries on NixOS.
        for path in ["/run/systemd/resolve", "/run/current-system", "/run/opengl-driver"] {
            add(&bind("--ro-bind-try", Path::new(path)).each_ref().map(|word| word.as_os_str()));
        }
        // The working directory stays visible if one of the mounts above covers it.
        if ["/tmp", "/var/tmp", "/run"]
            .iter()
            .any(|dir| cwd.starts_with(dir) && cwd != Path::new(dir))
        {
            add(&bind("--ro-bind", cwd).each_ref().map(|word| word.as_os_str()));
        }
        if self.options.allow_gpu {
            for path in gpu_devices() {
                add(&bind("--dev-bind-try", &path).each_ref().map(|word| word.as_os_str()));
            }
        }
        let own = std::iter::once(&self.runtime_dir).chain(&self.settings_dir);
        for path in own.chain(&self.options.allow_write) {
            add(&bind("--bind", path).each_ref().map(|word| word.as_os_str()));
        }
        if let Some(display) = self.x11_display {
            let socket = format!("/tmp/.X11-unix/X{display}");
            add(&bind("--ro-bind", Path::new(&socket)).each_ref().map(|word| word.as_os_str()));
        }
        add(&[OsStr::new("--unshare-ipc")]);
        if !self.options.allow_network {
            add(&[OsStr::new("--unshare-net")]);
        }
        add(&[OsStr::new("--chdir"), cwd.as_os_str()]);
        args
    }

    /// Stops the D-Bus daemon and its services, and deletes the private directories.
    pub fn close(&mut self) {
        if let Some(mut bus) = self.bus.take() {
            stop_group(&mut bus);
        }
        for dir in self.settings_dir.iter().chain([&self.runtime_dir]) {
            if let Err(error) = remove_private_dir(dir) {
                tracing::warn!("could not delete {}: {error}", dir.display());
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

/// The files that drivers use to reach the GPU.
fn gpu_devices() -> Vec<PathBuf> {
    let mut devices = vec![PathBuf::from("/dev/dri")];
    let files = fs::read_dir("/dev").into_iter().flatten().flatten();
    devices.extend(
        files
            .filter(|file| file.file_name().to_string_lossy().starts_with("nvidia"))
            .map(|file| file.path()),
    );
    devices
}

const APPARMOR: &str = "/sys/kernel/security";

/// Creates a lock file and locks it. The lock ends with this process.
fn lock_dir(dir: &Path) -> Result<File> {
    // The file gets its name after it is locked, so nobody sees it unlocked.
    let new = dir.join("lock.new");
    let file = File::create_new(&new)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    fs::rename(new, dir.join(LOCK))?;
    Ok(file)
}

/// Deletes the private directories of servers that were killed.
fn remove_leftovers(parent: &Path, prefix: &str) {
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let path = entry.path();
        let is_ours = entry.file_name().to_string_lossy().starts_with(prefix)
            && entry.metadata().is_ok_and(|m| m.is_dir() && m.uid() == getuid().as_raw());
        // Without a lock file, the directory is new or not from this program.
        let lock = path.join(LOCK);
        let is_file = fs::symlink_metadata(&lock).is_ok_and(|metadata| metadata.is_file());
        if !is_ours || !is_file {
            continue;
        }
        let Ok(file) = File::open(&lock) else { continue };
        if flock(&file, FlockOperation::NonBlockingLockExclusive).is_ok()
            && let Err(error) = remove_private_dir(&path)
        {
            tracing::warn!("could not delete {}: {error}", path.display());
        }
    }
}

/// The user's theme settings in dconf, in the format of `dconf dump`. `config` replaces
/// the user's config directory.
fn read_dconf_theme(config: Option<&Path>) -> Option<String> {
    let mut command = Command::new("dconf");
    command.args(["dump", DCONF_PATH]).stdin(Stdio::null()).stderr(Stdio::null());
    if let Some(config) = config {
        command.env("XDG_CONFIG_HOME", config);
    }
    let output = String::from_utf8(command.output().ok()?.stdout).ok()?;
    let is_theme =
        |line: &&str| line.split_once('=').is_some_and(|(key, _)| DCONF_KEYS.contains(&key));
    // Keys in deeper paths follow other headers.
    let section = output.strip_prefix("[/]\n")?.split("\n[").next()?;
    let lines: Vec<_> = section.lines().filter(is_theme).collect();
    (!lines.is_empty()).then(|| format!("[/]\n{}\n", lines.join("\n")))
}

const ACCESSIBILITY_SERVICE: &str = "org.a11y.Bus.service";

/// The installed program that starts the accessibility bus.
fn accessibility_launcher() -> Option<String> {
    let mut dirs: Vec<_> = env::split_paths(&data_dirs()).collect();
    dirs.push("/usr/share".into());
    dirs.iter().find_map(|dir| {
        let service = fs::read_to_string(dir.join("dbus-1/services").join(ACCESSIBILITY_SERVICE));
        let exec =
            service.ok()?.lines().find_map(|line| line.strip_prefix("Exec=").map(str::to_owned))?;
        exec.split_whitespace().next().map(str::to_owned)
    })
}

/// Starts the accessibility bus with `dbus-daemon`, as `dbus-broker` needs the user's
/// systemd. The settings backend keeps the launcher from changing the user's settings.
fn accessibility_service(launcher: &str) -> String {
    format!(
        "[D-BUS Service]\nName=org.a11y.Bus\nExec=/usr/bin/env GSETTINGS_BACKEND=memory \
         ATSPI_DBUS_IMPLEMENTATION=dbus-daemon {launcher} --launch-immediately\n"
    )
}

/// Variable and name in the settings directory.
const SETTINGS: [(&str, &str); 4] = [
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_DATA_HOME", "data"),
    ("XDG_STATE_HOME", "state"),
    ("XDG_CACHE_HOME", "cache"),
];

fn user_dir(variable: &str, default: &str) -> Option<PathBuf> {
    match env::var_os(variable) {
        Some(dir) if !dir.is_empty() => Some(dir.into()),
        _ => Some(env::home_dir()?.join(default)),
    }
}

/// The system data directories after the user's own. Apps read these but do not
/// write to them, so the user's icons and color schemes work with temporary settings.
fn data_dirs() -> OsString {
    let system = env::var_os("XDG_DATA_DIRS")
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let mut dirs = OsString::new();
    if let Some(user) = user_dir("XDG_DATA_HOME", ".local/share") {
        dirs.push(user);
        dirs.push(":");
    }
    dirs.push(system);
    dirs
}

/// Copies the theme settings. A file that cannot be copied is skipped: apps then
/// use their default look.
fn copy_theme(from: &Path, to: &Path) {
    for name in THEME {
        let source = from.join(name);
        if source.exists()
            && let Err(error) = copy_tree(&source, &to.join(name), 6)
        {
            tracing::warn!("could not copy {}: {error}", source.display());
        }
    }
}

/// Copies a file or directory and follows links, down to `depth` levels.
fn copy_tree(from: &Path, to: &Path, depth: u32) -> io::Result<()> {
    let metadata = fs::metadata(from)?;
    if metadata.is_file() {
        // Read and write instead of `fs::copy`, which would copy read-only permissions.
        return fs::write(to, fs::read(from)?);
    }
    if !metadata.is_dir() || depth == 0 {
        return Ok(());
    }
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let name = entry?.file_name();
        // GTK keeps the user's file chooser bookmarks next to its theme.
        if name != "bookmarks"
            && let Err(error) = copy_tree(&from.join(&name), &to.join(&name), depth - 1)
        {
            tracing::debug!("skipped {}: {error}", from.join(&name).display());
        }
    }
    Ok(())
}

/// Deletes a private directory. Portals and gvfs can mount the user's real files
/// inside a runtime directory, so this unmounts them and never deletes across mounts.
fn remove_private_dir(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let device = fs::symlink_metadata(dir)?.dev();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        for mount in mounts_under(dir) {
            let _ = Command::new("fusermount3")
                .args(["-u", "-z", "--"])
                .arg(mount)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        // Services that are still exiting can add files, so try more than once.
        match remove_tree(dir, device) {
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            result => return result,
        }
    }
}

fn mounts_under(dir: &Path) -> Vec<PathBuf> {
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mounts = mounts.lines().filter_map(|line| line.split(' ').nth(4)).map(PathBuf::from);
    mounts.filter(|mount| mount.starts_with(dir) && mount != dir).collect()
}

/// Deletes a directory tree that is completely on `device`. Does not follow links.
fn remove_tree(path: &Path, device: u64) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.dev() != device {
        return Err(io::Error::other(format!("{} is a mount point", path.display())));
    }
    if !metadata.is_dir() {
        return fs::remove_file(path);
    }
    for entry in fs::read_dir(path)? {
        remove_tree(&entry?.path(), device)?;
    }
    fs::remove_dir(path)
}

#[cfg(test)]
mod tests {
    use agent_desktop_compositor::{Compositor, Config};

    use super::*;
    use crate::apps::Apps;

    /// A complete desktop. Fields drop in order.
    struct Desktop {
        apps: Apps,
        session: Session,
        compositor: Compositor,
    }

    impl Desktop {
        fn start(options: Options) -> Self {
            let mut session = Session::create(options).unwrap();
            let compositor = Compositor::start_at(
                Config { x11: true, ..Default::default() },
                &session.wayland_socket(),
            )
            .unwrap();
            session.start_bus(compositor.x11_display()).unwrap();
            Self { apps: Apps::default(), session, compositor }
        }

        fn launch(&mut self, program: &str, args: &[&str], env: &HashMap<String, String>) -> u32 {
            let args: Vec<_> = args.iter().map(|arg| arg.to_string()).collect();
            self.apps.launch(&self.session, program, &args, None, env).unwrap()
        }

        /// Runs a shell script to its end and returns its state and output.
        fn run(&mut self, script: &str) -> String {
            // The marker shows that all output has arrived.
            let script = format!("{script}\necho end-of-output");
            let pid = self.launch("sh", &["-c", &script], &HashMap::new());
            wait_until("the script to end", || {
                let output = self.apps.output(pid).unwrap();
                let ended = output.contains("end-of-output");
                assert!(ended || !output.starts_with("exited"), "the script failed: {output}");
                (output.starts_with("exited") && ended).then_some(output)
            })
        }
    }

    fn wait_until<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(value) = check() {
                return value;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn environment_leads_only_to_the_private_session() {
        let mut desktop = Desktop::start(Options::default());
        let user = ["DISPLAY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];
        let env = user.map(|name| (name.to_owned(), "the-users-own".to_owned())).into();
        let pid = desktop.launch("env", &[], &env);
        let output = wait_until("env to print", || {
            Some(desktop.apps.output(pid).unwrap()).filter(|output| output.contains("ALSA_CONFIG"))
        });
        assert!(!output.contains("the-users-own"), "{output}");
        let dir = desktop.session.runtime_dir.display();
        let display = desktop.compositor.x11_display().expect("Xwayland is not installed");
        for line in [
            format!("\nDISPLAY=:{display}\n"),
            format!("XDG_RUNTIME_DIR={dir}\n"),
            format!("DBUS_SESSION_BUS_ADDRESS=unix:path={dir}/bus\n"),
            format!("PULSE_SERVER=unix:{dir}/no-audio\n"),
        ] {
            assert!(output.contains(&line), "{line} is missing from {output}");
        }
    }

    #[test]
    fn close_deletes_the_private_directories() {
        let mut desktop = Desktop::start(Options { temp_settings: true, ..Default::default() });
        let output =
            desktop.run("touch \"$XDG_CONFIG_HOME/app.conf\" && echo \"[$XDG_CONFIG_HOME]\"");
        let settings = desktop.session.settings_dir.clone().unwrap();
        assert!(output.contains(&format!("[{}/config]", settings.display())), "{output}");
        assert!(settings.join("config/app.conf").exists());

        let runtime = desktop.session.runtime_dir.clone();
        assert!(runtime.join("bus").exists() && runtime.join(WAYLAND_SOCKET).exists());
        desktop.apps.stop_all();
        desktop.session.close();
        assert!(!settings.exists() && !runtime.exists());
    }

    #[test]
    fn notifications_fail_at_once() {
        let mut desktop = Desktop::start(Options::default());
        let start = Instant::now();
        let output = desktop.run(
            "dbus-send --session --print-reply --dest=org.freedesktop.Notifications \
             /org/freedesktop/Notifications org.freedesktop.Notifications.GetCapabilities \
             2>&1 || echo refused",
        );
        assert!(output.contains("refused"), "{output}");
        assert!(start.elapsed() < Duration::from_secs(5), "{output}");
    }

    #[test]
    fn stop_ends_the_whole_group() {
        let mut desktop = Desktop::start(Options::default());
        let pid = desktop.launch("sh", &["-c", "sleep 60 & echo child=$!; wait"], &HashMap::new());
        let child = wait_until("the child", || {
            let output = desktop.apps.output(pid).unwrap();
            output.split_once("child=")?.1.split_once('\n').map(|(pid, _)| pid.to_owned())
        });
        desktop.apps.stop(pid).unwrap();
        assert!(desktop.apps.stop(pid).is_err());
        wait_until("the child to end", || {
            // An orphan stays a zombie until init reaps it.
            let status = fs::read_to_string(format!("/proc/{child}/status")).unwrap_or_default();
            (status.is_empty() || status.contains("State:\tZ")).then_some(())
        });
    }

    #[test]
    fn sandbox_blocks_files_and_network() {
        let allowed = tempfile::tempdir().unwrap();
        // The source directory is the working directory of this test.
        let blocked = Path::new(env!("CARGO_MANIFEST_DIR")).join("sandbox-test-file");
        let mut desktop = Desktop::start(Options {
            sandbox: true,
            allow_write: vec![allowed.path().to_owned()],
            ..Default::default()
        });
        let output = desktop.run(&format!(
            "touch '{0}' && echo wrote-blocked
             touch '{1}/file' && echo wrote-allowed
             touch \"$XDG_CONFIG_HOME/file\" /tmp/file && echo wrote-private
             tail -n +3 /proc/net/dev | grep -v ' lo:' && echo has-network
             dbus-send --session --print-reply --dest=org.freedesktop.DBus / \
                 org.freedesktop.DBus.GetId >/dev/null && echo has-bus
             test -e /run/dbus/system_bus_socket && echo has-system-bus",
            blocked.display(),
            allowed.path().display(),
        ));
        let escaped = blocked.exists();
        let _ = fs::remove_file(&blocked);
        assert!(!escaped, "{output}");
        assert!(allowed.path().join("file").exists(), "{output}");
        for expected in ["wrote-allowed", "wrote-private", "has-bus"] {
            assert!(output.contains(expected), "{expected} is missing from {output}");
        }
        for unexpected in ["wrote-blocked", "has-network", "has-system-bus"] {
            assert!(!output.contains(unexpected), "{output}");
        }
    }

    /// Portals look up the process that sent a request.
    #[test]
    fn sandboxed_apps_share_process_ids_with_the_bus() {
        let mut desktop = Desktop::start(Options { sandbox: true, ..Default::default() });
        let output = desktop.run(
            "pid=$(dbus-send --session --print-reply=literal --dest=org.freedesktop.DBus / \
                 org.freedesktop.DBus.GetConnectionUnixProcessID \
                 string:org.freedesktop.DBus | grep -o '[0-9]*$')
             echo \"name=$(cat /proc/$pid/comm) uid=$(id -u)\"
             readlink /proc/$pid/root
             ls /proc/self/fd | wc -l
             grep CapEff /proc/self/status",
        );
        let uid = getuid().as_raw();
        assert!(output.contains(&format!("name=dbus-daemon uid={uid}\n/\n")), "{output}");
        assert!(output.contains("CapEff:\t0000000000000000"), "{output}");
    }

    #[test]
    fn leftovers_of_killed_servers_are_deleted() {
        let parent = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let dir = parent.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("file"), "").unwrap();
            dir
        };
        let (killed, running) = (dir("agent-desktop-a"), dir("agent-desktop-b"));
        let (unknown, other) = (dir("agent-desktop-c"), dir("other"));
        drop(lock_dir(&killed).unwrap());
        drop(lock_dir(&other).unwrap());
        let _lock = lock_dir(&running).unwrap();
        remove_leftovers(parent.path(), RUNTIME_PREFIX);
        assert!(!killed.exists());
        assert!(running.exists() && unknown.exists() && other.exists());
    }

    #[test]
    fn gnome_theme_is_copied() {
        let source = Desktop::start(Options { temp_settings: true, ..Default::default() });
        let config = source.session.settings_dir.as_ref().unwrap().join("config");
        source
            .session
            .write_dconf("[/]\ngtk-theme='Test'\nclock-format='12h'\n[sub]\nfont-name='No'\n")
            .unwrap();
        let theme = read_dconf_theme(Some(&config)).unwrap();
        assert!(theme.contains("gtk-theme='Test'\n"), "{theme}");
        assert!(!theme.contains("clock-format") && !theme.contains("'No'"), "{theme}");
    }

    #[test]
    fn sandbox_options_need_the_sandbox() {
        assert!(Session::create(Options { allow_network: true, ..Default::default() }).is_err());
    }

    /// The first desktop stands for the user's own, where the app already runs.
    #[test]
    fn single_instance_app_opens_on_its_own_screen() {
        const APP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/single_instance.py");
        let env = HashMap::new();
        let windows = |desktop: &Desktop| desktop.compositor.windows().unwrap().len();
        let mut first = Desktop::start(Options { temp_settings: true, ..Default::default() });
        let mut second = Desktop::start(Options { temp_settings: true, ..Default::default() });

        first.launch("python3", &[APP], &env);
        wait_until("the first window", || (windows(&first) == 1).then_some(()));
        second.launch("python3", &[APP], &env);
        wait_until("the window on the second screen", || (windows(&second) == 1).then_some(()));
        assert_eq!(windows(&first), 1);

        // Within one session, the running copy opens the window and the new one exits.
        let pid = first.launch("python3", &[APP], &env);
        wait_until("a second window on the first screen", || (windows(&first) == 2).then_some(()));
        wait_until("the new copy to exit", || {
            first.apps.output(pid).unwrap().starts_with("exited").then_some(())
        });
        assert_eq!(windows(&second), 1);
    }

    #[test]
    fn theme_is_copied_without_bookmarks() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::create_dir(from.path().join("gtk-4.0")).unwrap();
        for file in ["kdeglobals", "gtk-4.0/settings.ini", "gtk-4.0/bookmarks", "private.conf"] {
            fs::write(from.path().join(file), file).unwrap();
        }
        copy_theme(from.path(), to.path());
        assert_eq!(fs::read_to_string(to.path().join("kdeglobals")).unwrap(), "kdeglobals");
        assert!(to.path().join("gtk-4.0/settings.ini").exists());
        assert!(!to.path().join("gtk-4.0/bookmarks").exists());
        assert!(!to.path().join("private.conf").exists());
    }

    #[test]
    fn deletion_stops_at_mounts_and_links() {
        let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(outside.path().join("file"), "").unwrap();
        symlink(outside.path(), dir.path().join("link")).unwrap();
        let device = fs::metadata(dir.path()).unwrap().dev();
        assert!(remove_tree(dir.path(), device + 1).is_err());
        assert!(dir.path().join("link").exists());
        remove_tree(dir.path(), device).unwrap();
        assert!(!dir.path().exists() && outside.path().join("file").exists());
    }
}

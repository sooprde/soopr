//! Lazy `xwayland-satellite` supervisor (`01_ARCHITECTURE.md` §2 `xwayland.rs`, M3b).
//!
//! `sooprwm` never links XWayland in-process. Instead it *owns the X11 listening sockets*
//! (`/tmp/.X11-unix/X<N>` plus the Linux abstract twin) and watches them from `calloop`.
//! While no X11 client exists there is **no `xwayland-satellite` process at all** (0 MB RAM).
//! The first X11 client that connects makes the socket readable, which spawns
//! `xwayland-satellite :<N> -listenfd <fd> [-listenfd <fd>]` and hands it the already
//! listening fds (socket activation). While the satellite runs the sources are parked
//! (`PostAction::Disable`); once it exits (it quits by itself when the last X11 client
//! disconnects) the sources are re-armed so the next X11 client lazily respawns it.

use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    os::{
        fd::{AsFd, AsRawFd},
        linux::net::SocketAddrExt,
        unix::{
            fs::PermissionsExt,
            net::{SocketAddr, UnixListener},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use smithay::reexports::calloop::{
    Interest, LoopHandle, Mode, PostAction, RegistrationToken, generic::Generic,
};

use crate::state::State;

/// Highest X11 display number probed when claiming a free `:<N>`.
pub const MAX_DISPLAY_NUM: u32 = 64;
/// Default satellite executable looked up in `$PATH`.
pub const DEFAULT_SATELLITE_PROGRAM: &str = "xwayland-satellite";
/// Environment override for the satellite executable (manual testing / non-standard installs).
pub const SATELLITE_PROGRAM_ENV: &str = "SOOPR_XWAYLAND_SATELLITE";
/// Grace period granted to the satellite after `SIGTERM` before it is `SIGKILL`ed on shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(1500);

/// Static filesystem/process parameters of the supervisor.
#[derive(Debug, Clone)]
pub struct SatelliteConfig {
    /// Executable to spawn on first X11 activity.
    pub program: OsString,
    /// Directory holding the `X<N>` unix socket (`/tmp/.X11-unix`).
    pub socket_dir: PathBuf,
    /// Directory holding the `.X<N>-lock` file (`/tmp`).
    pub lock_dir: PathBuf,
    /// `WAYLAND_DISPLAY` socket name the satellite connects back to.
    pub wayland_display: String,
}

impl SatelliteConfig {
    /// Production configuration rooted in `/tmp`, honouring [`SATELLITE_PROGRAM_ENV`].
    #[must_use]
    pub fn system_default(wayland_display: String) -> Self {
        let program = std::env::var_os(SATELLITE_PROGRAM_ENV)
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| OsString::from(DEFAULT_SATELLITE_PROGRAM));
        Self {
            program,
            socket_dir: PathBuf::from("/tmp/.X11-unix"),
            lock_dir: PathBuf::from("/tmp"),
            wayland_display,
        }
    }
}

/// Listening sockets + lock file claimed for one X11 display number.
#[derive(Debug)]
struct BoundDisplay {
    number: u32,
    fs_listener: UnixListener,
    abstract_listener: Option<UnixListener>,
    socket_path: PathBuf,
    lock_path: PathBuf,
}

impl BoundDisplay {
    fn listeners(&self) -> impl Iterator<Item = &UnixListener> {
        std::iter::once(&self.fs_listener).chain(self.abstract_listener.as_ref())
    }

    fn release_files(&self) {
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_file(&self.lock_path);
    }
}

#[derive(Debug)]
struct SourceSlot {
    token: RegistrationToken,
    enabled: bool,
}

/// Owns the X11 sockets and the (optional) running `xwayland-satellite` child.
#[derive(Debug)]
pub struct XWaylandSatelliteSupervisor {
    config: SatelliteConfig,
    bound: Option<BoundDisplay>,
    child: Option<Child>,
    sources: Vec<SourceSlot>,
    spawn_count: u64,
}

impl XWaylandSatelliteSupervisor {
    /// Supervisor with X11 support turned off (no sockets, nothing ever spawned).
    #[must_use]
    pub fn disabled(config: SatelliteConfig) -> Self {
        Self {
            config,
            bound: None,
            child: None,
            sources: Vec::new(),
            spawn_count: 0,
        }
    }

    /// Claims the first free X11 display and starts listening on it (no process is spawned).
    ///
    /// # Errors
    /// Returns a description when no display number in `0..=MAX_DISPLAY_NUM` could be claimed.
    pub fn bind(config: SatelliteConfig) -> Result<Self, String> {
        fs::create_dir_all(&config.socket_dir).map_err(|err| {
            format!(
                "failed to create X11 socket directory {}: {err}",
                config.socket_dir.display()
            )
        })?;
        // Best effort: the canonical directory is world-writable with the sticky bit.
        let _ = fs::set_permissions(&config.socket_dir, fs::Permissions::from_mode(0o1777));

        let mut last_err = String::from("no free X11 display number");
        for number in 0..=MAX_DISPLAY_NUM {
            match claim_display(&config, number) {
                Ok(Some(bound)) => {
                    return Ok(Self {
                        config,
                        bound: Some(bound),
                        child: None,
                        sources: Vec::new(),
                        spawn_count: 0,
                    });
                }
                Ok(None) => {}
                Err(err) => last_err = err,
            }
        }
        Err(format!(
            "unable to claim an X11 display in :0..:{MAX_DISPLAY_NUM}: {last_err}"
        ))
    }

    /// `DISPLAY` value (`:<N>`) exported to spawned clients, if X11 support is active.
    #[must_use]
    pub fn display_env(&self) -> Option<String> {
        self.bound.as_ref().map(|b| format!(":{}", b.number))
    }

    /// X11 display number, if X11 support is active.
    #[cfg(test)]
    #[must_use]
    pub fn display_number(&self) -> Option<u32> {
        self.bound.as_ref().map(|b| b.number)
    }

    /// `true` while an `xwayland-satellite` child is alive.
    #[cfg(test)]
    #[must_use]
    pub fn is_running(&mut self) -> bool {
        self.reap_exited();
        self.child.is_some()
    }

    /// Process id of the running satellite, if any.
    #[cfg(test)]
    #[must_use]
    pub fn child_pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Total number of satellite launches since startup (diagnostics / tests).
    #[cfg(test)]
    #[must_use]
    pub const fn spawn_count(&self) -> u64 {
        self.spawn_count
    }

    /// Registers one level-triggered `calloop` source per listening socket.
    ///
    /// # Errors
    /// Returns a description if a listener cannot be cloned or inserted into the event loop.
    pub fn register(&mut self, loop_handle: &LoopHandle<'static, State>) -> Result<(), String> {
        let Some(bound) = &self.bound else {
            return Ok(());
        };
        let mut clones = Vec::with_capacity(2);
        for listener in bound.listeners() {
            let clone = listener
                .try_clone()
                .map_err(|err| format!("failed to clone X11 listener: {err}"))?;
            clones.push(clone);
        }

        for (index, clone) in clones.into_iter().enumerate() {
            let token = loop_handle
                .insert_source(
                    Generic::new(clone, Interest::READ, Mode::Level),
                    move |_, _, state| Ok(state.core.xwayland_satellite.on_ready(index)),
                )
                .map_err(|err| format!("failed to register X11 listener in calloop: {err}"))?;
            self.sources.push(SourceSlot {
                token,
                enabled: true,
            });
        }
        Ok(())
    }

    /// Called when listener `index` became readable (an X11 client is knocking).
    ///
    /// Spawns the satellite once; later activations while it runs just park the source.
    pub fn on_ready(&mut self, index: usize) -> PostAction {
        self.reap_exited();
        if self.child.is_none() {
            match self.spawn() {
                Ok(()) => {}
                Err(err) => {
                    // Fail fast like a missing X server instead of busy-looping on a
                    // level-triggered readable socket.
                    tracing::error!(error = %err, "Failed to launch xwayland-satellite; dropping pending X11 connections");
                    self.drain_pending();
                    return PostAction::Continue;
                }
            }
        }
        if let Some(slot) = self.sources.get_mut(index) {
            slot.enabled = false;
        }
        PostAction::Disable
    }

    /// Reaps the satellite if it exited and, when it did, re-arms parked sources so the
    /// next X11 client lazily respawns it. Safe to call from `SIGCHLD` or any tick.
    pub fn reap(&mut self, loop_handle: &LoopHandle<'static, State>) {
        if self.reap_exited() {
            self.rearm(loop_handle);
        }
    }

    /// Non-blocking child reaper. Returns `true` if a running child was found exited.
    pub fn reap_exited(&mut self) -> bool {
        let Some(child) = &mut self.child else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => false,
            Ok(Some(status)) => {
                tracing::info!(%status, "xwayland-satellite exited; X11 sockets re-armed for lazy respawn");
                self.child = None;
                true
            }
            Err(err) => {
                tracing::warn!(error = %err, "Failed to poll xwayland-satellite; assuming it exited");
                self.child = None;
                true
            }
        }
    }

    fn rearm(&mut self, loop_handle: &LoopHandle<'static, State>) {
        for slot in &mut self.sources {
            if slot.enabled {
                continue;
            }
            match loop_handle.enable(&slot.token) {
                Ok(()) => slot.enabled = true,
                Err(err) => {
                    tracing::error!(error = %err, "Failed to re-arm X11 listener source");
                }
            }
        }
    }

    /// Launches `xwayland-satellite :<N> -listenfd <fd> [-listenfd <fd>]`.
    fn spawn(&mut self) -> Result<(), String> {
        let Some(bound) = &self.bound else {
            return Err(String::from("X11 support is disabled"));
        };

        // `dup(2)` yields inheritable descriptors (no `O_CLOEXEC`), which the child receives
        // by number; the originals stay close-on-exec and owned by the supervisor.
        let mut inheritable = Vec::with_capacity(2);
        for listener in bound.listeners() {
            let fd = rustix::io::dup(listener.as_fd())
                .map_err(|err| format!("failed to dup X11 listener fd: {err}"))?;
            inheritable.push(fd);
        }

        let mut cmd = Command::new(&self.config.program);
        cmd.arg(format!(":{}", bound.number));
        for fd in &inheritable {
            cmd.arg("-listenfd").arg(fd.as_raw_fd().to_string());
        }
        cmd.env("WAYLAND_DISPLAY", &self.config.wayland_display)
            .env_remove("WAYLAND_SOCKET")
            .stdin(Stdio::null());
        reset_child_signal_mask(&mut cmd);

        let child = cmd.spawn().map_err(|err| {
            format!(
                "failed to spawn {}: {err}",
                self.config.program.to_string_lossy()
            )
        })?;
        drop(inheritable);

        tracing::info!(
            pid = child.id(),
            display = bound.number,
            program = %self.config.program.to_string_lossy(),
            "Lazily spawned xwayland-satellite for first X11 client"
        );
        self.child = Some(child);
        self.spawn_count = self.spawn_count.saturating_add(1);
        Ok(())
    }

    /// Accepts and immediately drops every pending connection (only used when spawning failed).
    fn drain_pending(&self) {
        let Some(bound) = &self.bound else {
            return;
        };
        for listener in bound.listeners() {
            while let Ok((stream, _)) = listener.accept() {
                drop(stream);
            }
        }
    }

    /// Detaches `calloop` sources, terminates the satellite (`SIGTERM`, then `SIGKILL` after a
    /// grace period) and unlinks the socket + lock files. Idempotent.
    pub fn shutdown(&mut self, loop_handle: &LoopHandle<'static, State>) {
        for slot in self.sources.drain(..) {
            if !slot.enabled {
                // A parked source is already unregistered from the poller; re-arm it first so
                // that removal does not log a spurious `ENOENT`.
                let _ = loop_handle.enable(&slot.token);
            }
            loop_handle.remove(slot.token);
        }
        self.teardown();
    }

    fn teardown(&mut self) {
        if let Some(mut child) = self.child.take() {
            terminate_child(&mut child);
        }
        if let Some(bound) = self.bound.take() {
            bound.release_files();
            tracing::info!(
                display = bound.number,
                launches = self.spawn_count,
                "Released X11 display sockets"
            );
        }
    }
}

impl Drop for XWaylandSatelliteSupervisor {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// `calloop`'s `Signals` source blocks `SIGINT`/`SIGTERM`/`SIGCHLD` in the compositor, and the
/// blocked mask survives `execve`. Clear it in every spawned child process (`spawn_command`,
/// `spawn_default_terminal`, `[autostart]`, and `xwayland-satellite`) so children respond
/// normally to `SIGTERM` and `SIGINT`.
pub(crate) fn reset_child_signal_mask(cmd: &mut Command) {
    // SAFETY: the closure runs between `fork` and `exec` and only calls the async-signal-safe
    // `sigemptyset`/`sigprocmask`; it allocates nothing and touches no locks.
    unsafe {
        cmd.pre_exec(|| {
            let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
            if libc::sigemptyset(set.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::sigprocmask(libc::SIG_SETMASK, set.as_ptr(), std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn terminate_child(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    if let Some(pid) = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
    }
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Attempts to claim display `number`.
///
/// `Ok(None)` means the display is legitimately taken (live lock / live abstract socket).
fn claim_display(config: &SatelliteConfig, number: u32) -> Result<Option<BoundDisplay>, String> {
    let lock_path = config.lock_dir.join(format!(".X{number}-lock"));
    let socket_path = config.socket_dir.join(format!("X{number}"));

    if !create_lock(&lock_path, &socket_path)? {
        return Ok(None);
    }

    let release = || {
        let _ = fs::remove_file(&socket_path);
        let _ = fs::remove_file(&lock_path);
    };

    // A leftover socket without a live lock owner is stale.
    let _ = fs::remove_file(&socket_path);
    let fs_listener = match UnixListener::bind(&socket_path) {
        Ok(listener) => listener,
        Err(err) => {
            release();
            return Err(format!("bind {}: {err}", socket_path.display()));
        }
    };
    let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o777));

    let abstract_listener = match abstract_addr(&socket_path).and_then(|addr| {
        UnixListener::bind_addr(&addr).map_err(|err| (err.kind(), err.to_string()))
    }) {
        Ok(listener) => Some(listener),
        Err((ErrorKind::AddrInUse, _)) => {
            // Another X server owns the abstract name of this display.
            release();
            return Ok(None);
        }
        Err((_, msg)) => {
            tracing::warn!(display = number, error = %msg, "Abstract X11 socket unavailable; using filesystem socket only");
            None
        }
    };

    fs_listener
        .set_nonblocking(true)
        .map_err(|err| format!("set_nonblocking on {}: {err}", socket_path.display()))?;
    if let Some(listener) = &abstract_listener {
        listener
            .set_nonblocking(true)
            .map_err(|err| format!("set_nonblocking on abstract X11 socket: {err}"))?;
    }

    Ok(Some(BoundDisplay {
        number,
        fs_listener,
        abstract_listener,
        socket_path,
        lock_path,
    }))
}

fn abstract_addr(socket_path: &Path) -> Result<SocketAddr, (ErrorKind, String)> {
    SocketAddr::from_abstract_name(socket_path.as_os_str().as_encoded_bytes())
        .map_err(|err| (err.kind(), err.to_string()))
}

/// Exclusively creates `lock_path` (Xorg convention: pid right-aligned to 10 chars + `\n`).
/// Reclaims it when the recorded owner no longer exists. `Ok(false)` = live owner.
fn create_lock(lock_path: &Path, socket_path: &Path) -> Result<bool, String> {
    for _ in 0..2 {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(mut file) => {
                let _ = fs::set_permissions(lock_path, fs::Permissions::from_mode(0o444));
                file.write_all(format!("{:>10}\n", std::process::id()).as_bytes())
                    .map_err(|err| format!("write {}: {err}", lock_path.display()))?;
                return Ok(true);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                if lock_owner_alive(lock_path) {
                    return Ok(false);
                }
                tracing::info!(path = %lock_path.display(), "Reclaiming stale X11 lock file");
                let _ = fs::remove_file(lock_path);
                let _ = fs::remove_file(socket_path);
            }
            Err(err) => return Err(format!("create {}: {err}", lock_path.display())),
        }
    }
    Ok(false)
}

fn lock_owner_alive(lock_path: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(lock_path) else {
        // Unreadable lock: be conservative and treat the display as taken.
        return true;
    };
    match contents.trim().parse::<u32>() {
        Ok(pid) => Path::new("/proc").join(pid.to_string()).exists(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Read,
        os::unix::net::UnixStream,
        sync::atomic::{AtomicU32, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    struct TestDirs {
        root: PathBuf,
    }

    impl TestDirs {
        fn new() -> Result<Self, String> {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .subsec_nanos();
            let root = std::env::temp_dir().join(format!(
                "soopr-xw-{}-{}-{nanos}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).map_err(|e| e.to_string())?;
            Ok(Self { root })
        }

        fn config(&self, program: impl Into<OsString>) -> SatelliteConfig {
            SatelliteConfig {
                program: program.into(),
                socket_dir: self.root.join("x11-unix"),
                lock_dir: self.root.clone(),
                wayland_display: String::from("wayland-test"),
            }
        }
    }

    impl Drop for TestDirs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> Result<PathBuf, String> {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).map_err(|e| e.to_string())?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        Ok(path)
    }

    fn wait_for_exit(sup: &mut XWaylandSatelliteSupervisor) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if sup.reap_exited() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn bind_is_lazy_and_cleans_up_sockets_on_drop() -> Result<(), String> {
        let dirs = TestDirs::new()?;
        let cfg = dirs.config("/nonexistent/xwayland-satellite");
        let (socket, lock) = {
            let mut sup = XWaylandSatelliteSupervisor::bind(cfg.clone())?;
            let n = sup.display_number().ok_or("display not bound")?;
            assert_eq!(sup.display_env(), Some(format!(":{n}")));
            // Lazy contract: sockets exist, process does not.
            assert!(!sup.is_running());
            assert_eq!(sup.spawn_count(), 0);
            assert!(sup.child_pid().is_none());
            let socket = cfg.socket_dir.join(format!("X{n}"));
            let lock = cfg.lock_dir.join(format!(".X{n}-lock"));
            assert!(socket.exists() && lock.exists());
            (socket, lock)
        };
        assert!(!socket.exists(), "socket must be unlinked on drop");
        assert!(!lock.exists(), "lock must be unlinked on drop");
        Ok(())
    }

    #[test]
    fn second_supervisor_skips_live_lock_and_reclaims_stale_one() -> Result<(), String> {
        let dirs = TestDirs::new()?;
        let first = XWaylandSatelliteSupervisor::bind(dirs.config("true"))?;
        let second = XWaylandSatelliteSupervisor::bind(dirs.config("true"))?;
        assert_ne!(first.display_number(), second.display_number());
        drop(second);

        // Stale lock: pid that cannot exist.
        let stale = dirs.root.join(".X5-lock");
        fs::write(&stale, "4194999999\n").map_err(|e| e.to_string())?;
        assert!(!lock_owner_alive(&stale));
        let reclaimed = create_lock(&stale, &dirs.root.join("X5"))?;
        assert!(reclaimed, "stale lock must be reclaimed");
        let _ = fs::remove_file(&stale);
        drop(first);
        Ok(())
    }

    #[test]
    fn activation_spawns_satellite_with_display_and_inherited_listenfd() -> Result<(), String> {
        let dirs = TestDirs::new()?;
        let out = dirs.root.join("args.txt");
        let script = write_script(
            &dirs.root,
            "fake-satellite",
            &format!(
                "printf '%s\\n' \"$@\" > '{out}'\n\
                 if [ -e \"/proc/self/fd/$3\" ]; then echo fd-open >> '{out}'; fi\n\
                 echo \"wl=$WAYLAND_DISPLAY\" >> '{out}'\n\
                 while [ ! -f '{out}.done' ]; do sleep 0.01; done",
                out = out.display()
            ),
        )?;
        let mut sup = XWaylandSatelliteSupervisor::bind(dirs.config(&script))?;
        let n = sup.display_number().ok_or("display not bound")?;
        sup.sources.push(SourceSlot {
            token: dummy_token()?,
            enabled: true,
        });

        assert!(
            !sup.is_running(),
            "nothing may run before the first X11 client"
        );
        assert_eq!(sup.on_ready(0), PostAction::Disable);
        assert_eq!(sup.spawn_count(), 1);
        // A second activation while running must not spawn again.
        assert_eq!(sup.on_ready(0), PostAction::Disable);
        assert_eq!(sup.spawn_count(), 1);
        // Keep the fixture alive across both activations even on a busy builder.
        fs::write(out.with_extension("txt.done"), b"").map_err(|e| e.to_string())?;
        assert!(wait_for_exit(&mut sup), "fake satellite should exit");

        let recorded = fs::read_to_string(&out).map_err(|e| e.to_string())?;
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines.first().copied(), Some(format!(":{n}").as_str()));
        assert_eq!(lines.get(1).copied(), Some("-listenfd"));
        assert!(
            recorded.contains("fd-open"),
            "listen fd must be inherited: {recorded}"
        );
        assert!(recorded.contains("wl=wayland-test"));
        Ok(())
    }

    #[test]
    fn spawn_failure_drops_pending_connections_without_busy_loop() -> Result<(), String> {
        let dirs = TestDirs::new()?;
        let mut sup =
            XWaylandSatelliteSupervisor::bind(dirs.config("/nonexistent/xwayland-satellite"))?;
        let n = sup.display_number().ok_or("display not bound")?;
        let mut client = UnixStream::connect(dirs.root.join("x11-unix").join(format!("X{n}")))
            .map_err(|e| e.to_string())?;

        assert_eq!(sup.on_ready(0), PostAction::Continue);
        assert_eq!(sup.spawn_count(), 0);
        assert!(!sup.is_running());

        // The pending connection was accepted and dropped: peer sees EOF.
        let mut buf = [0_u8; 1];
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        let read = client.read(&mut buf).map_err(|e| e.to_string())?;
        assert_eq!(read, 0);
        Ok(())
    }

    #[test]
    fn shutdown_terminates_running_satellite_with_sigterm() -> Result<(), String> {
        let dirs = TestDirs::new()?;
        let script = write_script(&dirs.root, "sleepy-satellite", "exec sleep 30")?;
        let mut sup = XWaylandSatelliteSupervisor::bind(dirs.config(&script))?;
        let n = sup.display_number().ok_or("display not bound")?;

        // Mimic the compositor: `calloop::Signals` leaves SIGTERM blocked in the parent. The
        // supervisor must clear that mask in the child or SIGTERM would be ignored.
        block_sigterm_in_this_thread(true);
        let status = sup.on_ready(0);
        block_sigterm_in_this_thread(false);
        assert_eq!(status, PostAction::Disable);
        let pid = sup.child_pid().ok_or("child missing")?;
        assert!(Path::new("/proc").join(pid.to_string()).exists());

        let socket = dirs.root.join("x11-unix").join(format!("X{n}"));
        let started = Instant::now();
        sup.teardown();
        assert!(
            started.elapsed() < Duration::from_millis(1000),
            "SIGTERM must stop the satellite without waiting for the SIGKILL grace period"
        );
        assert!(!sup.is_running());
        assert!(!socket.exists());
        Ok(())
    }

    fn block_sigterm_in_this_thread(block: bool) {
        // SAFETY: plain `pthread_sigmask` on the calling test thread with a locally initialised set.
        unsafe {
            let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
            libc::sigemptyset(set.as_mut_ptr());
            libc::sigaddset(set.as_mut_ptr(), libc::SIGTERM);
            let how = if block {
                libc::SIG_BLOCK
            } else {
                libc::SIG_UNBLOCK
            };
            libc::pthread_sigmask(how, set.as_ptr(), std::ptr::null_mut());
        }
    }

    /// Produces a syntactically valid token for tests that do not run a real event loop.
    fn dummy_token() -> Result<RegistrationToken, String> {
        let event_loop: smithay::reexports::calloop::EventLoop<'static, ()> =
            smithay::reexports::calloop::EventLoop::try_new().map_err(|e| e.to_string())?;
        let (a, _b) = UnixStream::pair().map_err(|e| e.to_string())?;
        event_loop
            .handle()
            .insert_source(Generic::new(a, Interest::READ, Mode::Level), |_, _, ()| {
                Ok(PostAction::Continue)
            })
            .map_err(|e| e.to_string())
    }
}

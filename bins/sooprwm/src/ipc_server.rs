use std::{
    cell::Cell,
    collections::VecDeque,
    fs,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use indexmap::{IndexMap, IndexSet};
use slotmap::{Key, SlotMap, new_key_type};
use smithay::{
    desktop::layer_map_for_output,
    reexports::calloop::{
        EventSource, Interest, LoopHandle, Mode, Poll, PostAction, Readiness, RegistrationToken,
        Token, TokenFactory, generic::Generic,
    },
    wayland::{
        compositor,
        shell::wlr_layer::{KeyboardInteractivity, Layer as WlrLayer},
        xdg_toplevel_icon::ToplevelIconCachedState,
        xdg_toplevel_tag::XdgToplevelTagSurfaceData,
    },
};
use soopr_config::{
    load_and_validate_config, parse_and_validate_str, set_dotted_key_preserving_format,
};
use soopr_core::{
    animation::CubicBezier,
    geometry::LogicalRect,
    id::{OutputId, WindowId, WorkspaceId},
    layout::{Direction, LayoutOp, TargetMode, WorkspaceTarget, workspace::WorkspaceKind},
};
use soopr_ipc::{
    Action, DpmsAction, Event, IpcDirection, LayerInfo, LayerInteractivityInfo, LayerLevelInfo,
    MAX_REQUEST_LINE_BYTES, OutputInfo, RectInfo, Reply, Request, Response, WindowInfo,
    WindowModeInfo, WorkspaceInfo, WorkspaceModeInfo, WorkspaceModes, encode_ndjson_line,
};

use crate::{
    backend::Backend,
    input::KeyboardFocusTarget,
    protocols::layer::{main_layer_surface_logical_rect, surface_has_standard_or_fast_buffer},
    state::{State, WindowMode},
};

/// Hard per-client outbound message count ceiling (`02_WM_SPEC.md` §5.3 & Architectural Invariant #9).
pub const MAX_QUEUED_EVENTS: usize = 256;

/// Hard per-client outbound byte ceiling (`1 MiB`, `02_WM_SPEC.md` §5.3 & Architectural Invariant #9).
pub const MAX_QUEUED_BYTES: usize = 1_048_576;

/// Hard concurrent connected-client ceiling so a single `SO_PEERCRED`-validated user cannot exhaust
/// compositor file descriptors with unbounded inbound `UnixStream` registrations.
pub const MAX_CONCURRENT_IPC_CLIENTS: usize = 64;

/// Pinned Smithay git commit hash reported by `sooprctl version` (`01_ARCHITECTURE.md` §1.1).
pub const SMITHAY_PINNED_REV: &str = "840be4e6db402d2c3d92e624955e805a68604454";

/// Small kernel `SO_SNDBUF` ceiling so frozen (`SIGSTOP`) clients hit `WouldBlock` rapidly and
/// enforce the exact userspace `MAX_QUEUED_EVENTS` (`256`) ring quota across all Linux sysctl configs,
/// while healthy streaming clients continue receiving `1 MiB`+ bursts via `calloop` `EPOLLOUT`.
const KERNEL_SOCKET_SNDBUF_BYTES: usize = 4_096;

fn signal_caught(status: &str, sig: i32) -> bool {
    if !(1..=64).contains(&sig) {
        return false;
    }
    let bit = 1u64 << (sig - 1);
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigCgt:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .is_some_and(|mask| mask & bit != 0)
}

#[derive(Default)]
struct WaybarRefresh {
    modes: bool,
    minimized: bool,
    caffeine: bool,
    telemetry: bool,
}

fn notify_waybar(display: &str, refresh: WaybarRefresh) {
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

    let Ok(processes) = fs::read_dir("/proc") else {
        return;
    };
    let uid = rustix::process::getuid().as_raw();
    let display = format!("WAYLAND_DISPLAY={display}");
    for entry in processes.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse().ok())
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        let dir = entry.path();
        if !entry.metadata().is_ok_and(|meta| meta.uid() == uid)
            || !fs::read(dir.join("comm")).is_ok_and(|name| name == b"waybar\n")
        {
            continue;
        }
        // A manually started bar may have a different session ID. Match our
        // Wayland display and pin the process before checking its handlers.
        let Ok(fd) = pidfd_open(pid, PidfdFlags::empty()) else {
            continue;
        };
        if !fs::read(dir.join("environ"))
            .is_ok_and(|env| env.split(|b| *b == 0).any(|v| v == display.as_bytes()))
        {
            continue;
        }
        for (dirty, offset) in [
            (refresh.modes, 8),
            (refresh.minimized, 9),
            (refresh.caffeine, 10),
            (refresh.telemetry, 11),
        ] {
            if !dirty {
                continue;
            }
            let sig = libc::SIGRTMIN() + offset;
            // An unhandled real-time signal terminates Waybar during startup/reload.
            if let Ok(status) = fs::read_to_string(dir.join("status"))
                && status.lines().any(|line| line == "Name:\twaybar")
                && signal_caught(&status, sig)
            {
                // SAFETY: these are valid Linux real-time signals.
                let signal = unsafe { Signal::from_raw_unchecked(sig) };
                let _ = pidfd_send_signal(&fd, signal);
            }
        }
    }
}

new_key_type! {
    /// Generational key for connected IPC client sockets.
    pub struct IpcClientId;
}

/// Safe `calloop::EventSource` wrapper around `Generic<UnixStream>` supporting zero-`unsafe`
/// dynamic switching between `Interest::READ` and `Interest::BOTH` via `Rc<Cell<bool>>`.
struct IpcSocketSource {
    inner: Generic<UnixStream>,
    want_write: Rc<Cell<bool>>,
}

impl IpcSocketSource {
    fn new(stream: UnixStream, want_write: Rc<Cell<bool>>) -> Self {
        let interest = if want_write.get() {
            Interest::BOTH
        } else {
            Interest::READ
        };
        Self {
            inner: Generic::new(stream, interest, Mode::Level),
            want_write,
        }
    }
}

impl EventSource for IpcSocketSource {
    type Event = Readiness;
    type Metadata = ();
    type Ret = Result<PostAction, io::Error>;
    type Error = io::Error;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        mut callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        self.inner
            .process_events(readiness, token, |r, _| callback(r, &mut ()))
    }

    fn register(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.inner.interest = if self.want_write.get() {
            Interest::BOTH
        } else {
            Interest::READ
        };
        self.inner.register(poll, token_factory)
    }

    fn reregister(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.inner.interest = if self.want_write.get() {
            Interest::BOTH
        } else {
            Interest::READ
        };
        self.inner.reregister(poll, token_factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.inner.unregister(poll)
    }
}

struct IpcClient {
    stream: UnixStream,
    read_buf: Vec<u8>,
    out_queue: VecDeque<Arc<[u8]>>,
    front_written_offset: usize,
    queued_bytes: usize,
    is_event_stream: bool,
    want_write: Rc<Cell<bool>>,
    token: Option<RegistrationToken>,
}

/// Coalesced intra-tick state changes flushed at the end of each `calloop` dispatch iteration
/// (`02_WM_SPEC.md` §5.3).
#[derive(Default)]
pub struct PendingIpcEvents {
    pub outputs_dirty: bool,
    pub workspaces_dirty: bool,
    pub minimized_dirty: bool,
    pub activated_workspace: Option<(u64, String, String, bool)>,
    pub windows_full_dirty: bool,
    pub changed_windows: IndexSet<WindowId>,
    pub closed_windows: IndexSet<u64>,
    pub urgency_changes: IndexMap<u64, bool>,
    pub theme_dirty: bool,
    pub kb_layout_changed: Option<(String, u32)>,
    pub submap_changed: Option<String>,
    pub config_outcome: Option<Result<(), String>>,
}

impl PendingIpcEvents {
    fn clear(&mut self) {
        self.outputs_dirty = false;
        self.workspaces_dirty = false;
        self.activated_workspace = None;
        self.windows_full_dirty = false;
        self.changed_windows.clear();
        self.closed_windows.clear();
        self.urgency_changes.clear();
        self.theme_dirty = false;
        self.kb_layout_changed = None;
        self.submap_changed = None;
        self.config_outcome = None;
    }
}

/// Non-blocking Unix domain NDJSON IPC server state (`$SOOPR_SOCKET`).
pub struct IpcServerState {
    pub socket_path: PathBuf,
    clients: SlotMap<IpcClientId, IpcClient>,
    pub pending: PendingIpcEvents,
    last_emitted_focus: Option<u64>,
    last_emitted_active_ws_per_output: IndexMap<OutputId, WorkspaceId>,
    last_emitted_submap: String,
    #[expect(
        dead_code,
        reason = "Retains UnixListener registration in calloop for compositor lifetime"
    )]
    listener_token: Option<RegistrationToken>,
}

impl Drop for IpcServerState {
    fn drop(&mut self) {
        if !self.socket_path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

/// Computes `$XDG_RUNTIME_DIR/soopr.<WAYLAND_DISPLAY>.<PID>.sock` (`02_WM_SPEC.md` §5.1).
#[must_use]
pub fn compute_ipc_socket_path(wayland_display: &str) -> PathBuf {
    let base_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let pid = std::process::id();
    base_dir.join(format!("soopr.{wayland_display}.{pid}.sock"))
}

impl IpcServerState {
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            socket_path: PathBuf::new(),
            clients: SlotMap::with_key(),
            pending: PendingIpcEvents::default(),
            last_emitted_focus: None,
            last_emitted_active_ws_per_output: IndexMap::new(),
            last_emitted_submap: String::from("default"),
            listener_token: None,
        }
    }

    /// Binds a non-blocking `UnixListener` at `socket_path` and registers it in `loop_handle`.
    pub fn bind_and_register(
        socket_path: PathBuf,
        loop_handle: &LoopHandle<'static, State>,
    ) -> Result<Self, String> {
        if let Some(parent) = socket_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if socket_path.exists() {
            let _ = fs::remove_file(&socket_path);
        }

        let listener = UnixListener::bind(&socket_path).map_err(|err| {
            format!(
                "failed to bind IPC UnixListener at `{}`: {err}",
                socket_path.display()
            )
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|err| format!("failed to set IPC UnixListener non-blocking: {err}"))?;

        // `umask` frequently leaves freshly bound sockets at `0755`, which exposes the control
        // socket to every local user in world-writable fallback dirs such as `/tmp`.
        if let Err(err) = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)) {
            tracing::warn!(
                path = %socket_path.display(),
                error = %err,
                "failed to tighten IPC socket mode to 0600 (continuing)"
            );
        }

        let listener_token = loop_handle
            .insert_source(
                Generic::new(listener, Interest::READ, Mode::Level),
                |_, listener_wrap, state| {
                    state.accept_pending_ipc_clients(listener_wrap);
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|err| format!("failed to register IPC UnixListener in calloop: {err}"))?;

        Ok(Self {
            socket_path,
            clients: SlotMap::with_key(),
            pending: PendingIpcEvents::default(),
            last_emitted_focus: None,
            last_emitted_active_ws_per_output: IndexMap::new(),
            last_emitted_submap: String::from("default"),
            listener_token: Some(listener_token),
        })
    }

    #[inline]
    #[must_use]
    pub fn has_event_subscribers(&self) -> bool {
        self.clients.values().any(|c| c.is_event_stream)
    }

    #[inline]
    pub fn mark_outputs_dirty(&mut self) {
        self.pending.outputs_dirty = true;
    }

    #[inline]
    pub fn mark_workspaces_dirty(&mut self) {
        self.pending.workspaces_dirty = true;
    }

    #[inline]
    pub fn mark_window_changed(&mut self, win_id: WindowId) {
        self.pending.changed_windows.insert(win_id);
    }

    #[inline]
    pub fn mark_window_closed(&mut self, win_id: WindowId) {
        self.pending.changed_windows.shift_remove(&win_id);
        self.pending.closed_windows.insert(win_id.data().as_ffi());
        self.pending.workspaces_dirty = true;
    }

    #[inline]
    pub fn mark_window_urgency(&mut self, win_id: WindowId, urgent: bool) {
        self.pending
            .urgency_changes
            .insert(win_id.data().as_ffi(), urgent);
        self.pending.workspaces_dirty = true;
    }

    #[inline]
    pub fn mark_theme_changed(&mut self) {
        self.pending.theme_dirty = true;
    }

    #[inline]
    pub fn mark_kb_layout_changed(&mut self, layout_name: String, index: u32) {
        self.pending.kb_layout_changed = Some((layout_name, index));
    }

    #[inline]
    pub fn mark_submap_changed(&mut self, name: String) {
        self.pending.submap_changed = Some(name);
    }

    #[inline]
    pub fn mark_config_reloaded(&mut self) {
        self.pending.config_outcome = Some(Ok(()));
        self.pending.outputs_dirty = true;
        self.pending.workspaces_dirty = true;
        self.pending.windows_full_dirty = true;
    }

    #[inline]
    pub fn mark_config_reload_failed(&mut self, error: String) {
        self.pending.config_outcome = Some(Err(error));
    }

    fn disconnect_client(
        &mut self,
        client_id: IpcClientId,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        if let Some(client) = self.clients.remove(client_id)
            && let Some(token) = client.token
        {
            loop_handle.remove(token);
        }
    }

    /// Enqueues a single pre-framed NDJSON byte slice (`...\n`) onto `client_id`, attempting a
    /// non-blocking write first and disconnecting stalled/`SIGSTOP` clients if `256` messages or
    /// `1 MiB` outbound quota is exceeded (`02_WM_SPEC.md` §5.3 & Invariant #9).
    fn enqueue_raw_line(
        &mut self,
        client_id: IpcClientId,
        line: Arc<[u8]>,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        let outcome = {
            let Some(client) = self.clients.get_mut(client_id) else {
                return;
            };

            // Fast path: if queue is currently empty, try non-blocking write directly.
            let mut offset = 0_usize;
            if client.out_queue.is_empty() {
                while offset < line.len() {
                    let Some(rem) = line.get(offset..) else {
                        break;
                    };
                    match client.stream.write(rem) {
                        Ok(0) => return self.disconnect_client(client_id, loop_handle),
                        Ok(n) => offset = offset.saturating_add(n),
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => return self.disconnect_client(client_id, loop_handle),
                    }
                }
                if offset >= line.len() {
                    return;
                }
            }

            let remaining_bytes = line.len().saturating_sub(offset);
            let would_exceed_msgs = client.out_queue.len() >= MAX_QUEUED_EVENTS;
            let would_exceed_bytes =
                client.queued_bytes.saturating_add(remaining_bytes) > MAX_QUEUED_BYTES;

            if would_exceed_msgs || would_exceed_bytes {
                Err((client.out_queue.len(), client.queued_bytes))
            } else {
                if client.out_queue.is_empty() {
                    client.front_written_offset = offset;
                }
                client.out_queue.push_back(line);
                client.queued_bytes = client.queued_bytes.saturating_add(remaining_bytes);

                let needs_reregister = !client.want_write.get();
                client.want_write.set(true);
                Ok(needs_reregister.then_some(client.token).flatten())
            }
        };

        match outcome {
            Ok(Some(token)) => {
                let _ = loop_handle.update(&token);
            }
            Ok(None) => {}
            Err((queued_msgs, queued_bytes)) => {
                tracing::warn!(
                    ?client_id,
                    queued_msgs,
                    queued_bytes,
                    "Dropping stalled IPC client"
                );
                self.disconnect_client(client_id, loop_handle);
            }
        }
    }

    fn broadcast_event(&mut self, event: &Event, loop_handle: &LoopHandle<'static, State>) {
        let Ok(bytes) = encode_ndjson_line(event) else {
            return;
        };
        let shared: Arc<[u8]> = Arc::from(bytes);

        let subscriber_ids: Vec<IpcClientId> = self
            .clients
            .iter()
            .filter_map(|(id, c)| c.is_event_stream.then_some(id))
            .collect();

        for client_id in subscriber_ids {
            // Drain any newly freed kernel buffer space first before enforcing the 256-msg quota.
            if self.try_flush_client(client_id).is_err() {
                self.disconnect_client(client_id, loop_handle);
                continue;
            }
            self.enqueue_raw_line(client_id, Arc::clone(&shared), loop_handle);
        }
    }

    /// Drains pending outbound frames until empty or `WouldBlock`.
    fn try_flush_client(&mut self, client_id: IpcClientId) -> Result<bool, ()> {
        let Some(client) = self.clients.get_mut(client_id) else {
            return Ok(false);
        };

        while let Some(front) = client.out_queue.front().cloned() {
            let Some(rem) = front.get(client.front_written_offset..) else {
                client.out_queue.pop_front();
                client.front_written_offset = 0;
                continue;
            };
            if rem.is_empty() {
                client.out_queue.pop_front();
                client.front_written_offset = 0;
                continue;
            }

            match client.stream.write(rem) {
                Ok(0) => return Err(()),
                Ok(n) => {
                    client.front_written_offset = client.front_written_offset.saturating_add(n);
                    client.queued_bytes = client.queued_bytes.saturating_sub(n);
                    if client.front_written_offset >= front.len() {
                        client.out_queue.pop_front();
                        client.front_written_offset = 0;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return Err(()),
            }
        }

        let empty = client.out_queue.is_empty();
        if empty {
            client.want_write.set(false);
        }
        Ok(empty)
    }
}

impl State {
    /// Accepts all pending incoming connections on `$SOOPR_SOCKET` without blocking.
    pub fn accept_pending_ipc_clients(&mut self, listener: &UnixListener) {
        loop {
            match listener.accept() {
                Ok((stream, _addr)) => {
                    if let Err(err) = self.register_ipc_stream(stream) {
                        tracing::warn!(error = %err, "Failed to register incoming IPC client");
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => {
                    tracing::warn!(error = %err, "IPC UnixListener accept error");
                    break;
                }
            }
        }
    }

    pub fn register_ipc_stream(&mut self, stream: UnixStream) -> Result<IpcClientId, String> {
        let peer_cred = rustix::net::sockopt::socket_peercred(&stream)
            .map_err(|err| format!("SO_PEERCRED lookup failed: {err}"))?;
        let compositor_uid = rustix::process::getuid().as_raw();
        if peer_cred.uid.as_raw() != compositor_uid {
            return Err(format!(
                "rejected IPC client: peer uid {} != compositor uid {compositor_uid}",
                peer_cred.uid.as_raw()
            ));
        }

        let live_clients = self.core.ipc.clients.len();
        if live_clients >= MAX_CONCURRENT_IPC_CLIENTS {
            return Err(format!(
                "rejected IPC client: {live_clients} live clients already at cap \
                 {MAX_CONCURRENT_IPC_CLIENTS}"
            ));
        }

        stream
            .set_nonblocking(true)
            .map_err(|err| format!("set_nonblocking failed: {err}"))?;
        let _ =
            rustix::net::sockopt::set_socket_send_buffer_size(&stream, KERNEL_SOCKET_SNDBUF_BYTES);

        let poll_stream = stream
            .try_clone()
            .map_err(|err| format!("try_clone failed: {err}"))?;
        let want_write = Rc::new(Cell::new(false));

        let client_id = self.core.ipc.clients.insert(IpcClient {
            stream,
            read_buf: Vec::with_capacity(256),
            out_queue: VecDeque::new(),
            front_written_offset: 0,
            queued_bytes: 0,
            is_event_stream: false,
            want_write: Rc::clone(&want_write),
            token: None,
        });

        let source = IpcSocketSource::new(poll_stream, want_write);
        match self
            .core
            .loop_handle
            .insert_source(source, move |readiness, (), state| {
                Ok(state.on_ipc_client_ready(client_id, readiness))
            }) {
            Ok(token) => {
                if let Some(client) = self.core.ipc.clients.get_mut(client_id) {
                    client.token = Some(token);
                }
                Ok(client_id)
            }
            Err(err) => {
                self.core.ipc.clients.remove(client_id);
                Err(format!("failed to insert IPC client into calloop: {err}"))
            }
        }
    }

    fn on_ipc_client_ready(&mut self, client_id: IpcClientId, readiness: Readiness) -> PostAction {
        if !self.core.ipc.clients.contains_key(client_id) {
            return PostAction::Remove;
        }

        let prev_want_write = self
            .core
            .ipc
            .clients
            .get(client_id)
            .is_some_and(|c| c.want_write.get());

        if readiness.writable && self.core.ipc.try_flush_client(client_id).is_err() {
            if let Some(mut removed) = self.core.ipc.clients.remove(client_id) {
                removed.token = None;
            }
            return PostAction::Remove;
        }

        if readiness.readable {
            let mut extracted_lines: Vec<Vec<u8>> = Vec::new();
            let mut disconnect = false;
            let mut line_too_long = false;

            if let Some(client) = self.core.ipc.clients.get_mut(client_id) {
                let mut scratch = [0_u8; 4_096];
                loop {
                    match client.stream.read(&mut scratch) {
                        Ok(0) => {
                            disconnect = true;
                            break;
                        }
                        Ok(n) => {
                            if let Some(chunk) = scratch.get(..n) {
                                client.read_buf.extend_from_slice(chunk);
                            }
                            if client.read_buf.len() > MAX_REQUEST_LINE_BYTES
                                && !client.read_buf.contains(&b'\n')
                            {
                                line_too_long = true;
                                break;
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            disconnect = true;
                            break;
                        }
                    }
                }

                if !disconnect && !line_too_long {
                    while let Some(nl_pos) = client.read_buf.iter().position(|&b| b == b'\n') {
                        let rest = client.read_buf.split_off(nl_pos.saturating_add(1));
                        let mut line = std::mem::replace(&mut client.read_buf, rest);
                        if line.last() == Some(&b'\n') {
                            line.pop();
                        }
                        if line.last() == Some(&b'\r') {
                            line.pop();
                        }
                        if line.len() > MAX_REQUEST_LINE_BYTES {
                            line_too_long = true;
                            break;
                        }
                        if !line.is_empty() && !client.is_event_stream {
                            extracted_lines.push(line);
                        }
                    }
                }
            }

            if line_too_long {
                tracing::warn!(
                    ?client_id,
                    "Disconnecting IPC client exceeding 64 KiB request limit"
                );
                if let Some(mut removed) = self.core.ipc.clients.remove(client_id) {
                    removed.token = None;
                }
                return PostAction::Remove;
            }

            if disconnect {
                if let Some(mut removed) = self.core.ipc.clients.remove(client_id) {
                    removed.token = None;
                }
                return PostAction::Remove;
            }

            for raw_line in extracted_lines {
                if !self.core.ipc.clients.contains_key(client_id) {
                    // Already removed via `disconnect_client`.
                    return PostAction::Continue;
                }
                self.process_ipc_request_line(client_id, &raw_line);
            }
        }

        let Some(client) = self.core.ipc.clients.get(client_id) else {
            return PostAction::Continue;
        };
        if client.want_write.get() != prev_want_write {
            PostAction::Reregister
        } else {
            PostAction::Continue
        }
    }

    fn process_ipc_request_line(&mut self, client_id: IpcClientId, raw_line: &[u8]) {
        let parsed: Result<Request, serde_json::Error> = serde_json::from_slice(raw_line);
        let loop_handle = self.core.loop_handle.clone();

        let req = match parsed {
            Ok(req) => req,
            Err(err) => {
                let err_reply: Reply = Err(format!("invalid NDJSON request: {err}"));
                if let Ok(bytes) = encode_ndjson_line(&err_reply) {
                    self.core
                        .ipc
                        .enqueue_raw_line(client_id, Arc::from(bytes), &loop_handle);
                }
                return;
            }
        };

        if matches!(req, Request::EventStream) {
            if let Some(client) = self.core.ipc.clients.get_mut(client_id) {
                client.is_event_stream = true;
            }

            // Contract (`02_WM_SPEC.md` §5.3): Immediately enqueue `Reply::Ok(Handled)` followed by
            // the 4 initial snapshot events (`outputs_changed`, `workspaces_changed`,
            // `windows_changed`, `theme_changed`) in exact deterministic order!
            let handshake: Reply = Ok(Response::Handled);
            let snap_outputs = Event::OutputsChanged {
                outputs: self.build_ipc_outputs(),
            };
            let snap_workspaces = Event::WorkspacesChanged {
                workspaces: self.build_ipc_workspaces(),
            };
            let snap_windows = Event::WindowsChanged {
                windows: self.build_ipc_windows(),
            };
            let snap_theme = Event::ThemeChanged {
                theme: self.core.active_theme.clone(),
            };

            if let Ok(line1) = encode_ndjson_line(&handshake) {
                self.core
                    .ipc
                    .enqueue_raw_line(client_id, Arc::from(line1), &loop_handle);
            }
            for snap_evt in [snap_outputs, snap_workspaces, snap_windows, snap_theme] {
                if let Ok(line) = encode_ndjson_line(&snap_evt) {
                    self.core
                        .ipc
                        .enqueue_raw_line(client_id, Arc::from(line), &loop_handle);
                }
            }
            return;
        }

        let reply = self.execute_ipc_request(req);
        if let Ok(bytes) = encode_ndjson_line(&reply) {
            self.core
                .ipc
                .enqueue_raw_line(client_id, Arc::from(bytes), &loop_handle);
        }
    }

    pub(crate) fn persist_settings(
        &mut self,
        edits: &[(&str, &str)],
    ) -> Result<soopr_config::ValidatedConfig, String> {
        let validated =
            soopr_config::edit::persist_dotted_keys_atomic(&self.core.config_path, edits)
                .map_err(|err| err.to_string())?;
        if self.core.config_watcher.is_some() {
            self.core.pending_config_write = Some(Arc::clone(&validated.config));
        }
        self.core.ipc.mark_config_reloaded();
        self.core.ephemeral_config_toml = None;
        Ok(validated)
    }

    fn execute_ipc_request(&mut self, req: Request) -> Reply {
        match req {
            Request::Version => Ok(Response::Version {
                version: String::from(env!("CARGO_PKG_VERSION")),
                commit: option_env!("GIT_HASH")
                    .unwrap_or("clean-room-m3a")
                    .to_owned(),
                smithay_rev: String::from(SMITHAY_PINNED_REV),
            }),
            Request::Outputs => Ok(Response::Outputs(self.build_ipc_outputs())),
            Request::Workspaces => Ok(Response::Workspaces(self.build_ipc_workspaces())),
            Request::WorkspaceModes => Ok(Response::WorkspaceModes(self.build_workspace_modes())),
            Request::DockStatus => Ok(Response::DockStatus {
                active: self.core.config.dock.active(),
            }),
            Request::DockSetMode { mode, persist } => {
                if !matches!(mode.as_str(), "off" | "intellihide" | "always_visible") {
                    return Err("invalid dock mode".into());
                }
                self.update_dock("dock.mode", &format!("'{mode}'"), persist)?;
                Ok(Response::Handled)
            }
            Request::DockPin { app_id, persist } => {
                self.pin_dock(&app_id, true, persist)?;
                Ok(Response::Handled)
            }
            Request::DockUnpin { app_id, persist } => {
                self.pin_dock(&app_id, false, persist)?;
                Ok(Response::Handled)
            }
            Request::Volume(action) => {
                if self.core.greeter.is_some() || self.is_session_locked() {
                    return Err("volume control unavailable while locked".into());
                }
                self.volume_press(action)?;
                Ok(Response::Handled)
            }
            Request::OsdShow { kind, value, label } => {
                kind.validate(&value, label.as_deref())?;
                self.show_osd(kind, value, label);
                Ok(Response::Handled)
            }
            Request::CaffeineStatus => Ok(Response::CaffeineStatus {
                enabled: self.core.idle.caffeine,
            }),
            Request::CaffeineToggle => {
                let enabled = !self.core.idle.caffeine;
                self.core.idle.caffeine = enabled;
                self.core.idle.sleep_block = (enabled && matches!(self.backend, Backend::Tty(_)))
                    .then(crate::backend::tty::sleep::block_idle_sleep);
                self.refresh_idle_inhibition();
                self.notify_user_input_activity();
                self.refresh_waybar(WaybarRefresh {
                    caffeine: true,
                    ..Default::default()
                });
                self.show_osd(
                    soopr_ipc::OsdKind::Caffeine,
                    if enabled { "On" } else { "Off" }.into(),
                    None,
                );
                Ok(Response::CaffeineStatus { enabled })
            }
            Request::SysmonLatest => Ok(Response::SysmonHistory(
                self.core.sysmon.latest().cloned().into_iter().collect(),
            )),
            Request::SysmonHistory => Ok(Response::SysmonHistory(self.core.sysmon.snapshot())),
            Request::PerfStatus => Ok(Response::PerfStatus(
                self.core.performance.status(&self.core.config),
            )),
            Request::PerfSet { profile, persist } => {
                self.set_profile(profile, persist)?;
                Ok(Response::Handled)
            }
            Request::NightLightStatus => {
                let cfg = self.core.config.night_light;
                Ok(Response::NightLightStatus(soopr_ipc::NightLightStatus {
                    enabled: cfg.enabled,
                    temperature_k: cfg.temperature_k,
                }))
            }
            Request::NightLightSet {
                state,
                temperature_k,
                persist,
            } => {
                use soopr_ipc::NightLightAction;
                if temperature_k.is_some_and(|k| !(2500..=6500).contains(&k)) {
                    return Err("temperature must be 2500..=6500 K".into());
                }
                let mut cfg = self.core.config.night_light;
                cfg.enabled = match state {
                    NightLightAction::On => true,
                    NightLightAction::Off => false,
                    NightLightAction::Toggle => !cfg.enabled,
                };
                if let Some(k) = temperature_k {
                    cfg.temperature_k = k;
                }
                if persist {
                    self.persist_settings(&[
                        ("night_light.enabled", &cfg.enabled.to_string()),
                        ("night_light.temperature_k", &cfg.temperature_k.to_string()),
                    ])?;
                }
                Arc::make_mut(&mut self.core.config).night_light = cfg;
                self.schedule_all_outputs_redraw();
                Ok(Response::Handled)
            }
            Request::Windows => Ok(Response::Windows(self.build_ipc_windows())),
            Request::Minimized => Ok(Response::Minimized(
                self.core
                    .minimized
                    .keys()
                    .rev()
                    .filter_map(|&id| {
                        let win = self.core.windows.get(id)?;
                        Some(soopr_ipc::MinimizedWindow {
                            id: id.data().as_ffi(),
                            app_id: win.app_id.clone(),
                            title: win.title.clone(),
                            tier: match win.tier {
                                soopr_config::schema::WindowTier::Workspace => "workspace",
                                soopr_config::schema::WindowTier::Popup => "popup",
                            }
                            .into(),
                        })
                    })
                    .collect(),
            )),
            Request::ActiveWindow => Ok(Response::ActiveWindow(self.build_ipc_active_window())),
            Request::Shortcuts => serde_json::to_value(self.core.keymap.shortcuts())
                .map(Response::Shortcuts)
                .map_err(|e| e.to_string()),
            Request::WallpaperAccent(accent) => {
                if self.core.wallpaper_accent != accent {
                    self.core.wallpaper_accent = accent;
                    // New accents arrive immediately before wallpaper damage.
                    // Only a clear can be the final update without a frame.
                    if accent.is_none() {
                        self.schedule_all_outputs_redraw();
                    }
                }
                Ok(Response::Handled)
            }
            Request::Layers => Ok(Response::Layers(self.build_ipc_layers())),
            Request::Dispatch(action) => {
                self.execute_ipc_dispatch(action)?;
                Ok(Response::Handled)
            }
            Request::ReloadConfig => match load_and_validate_config(&self.core.config_path) {
                Ok(validated) => {
                    self.core.ephemeral_config_toml = None;
                    self.apply_validated_config(validated);
                    self.core.ipc.mark_config_reloaded();
                    Ok(Response::Handled)
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.core.ipc.mark_config_reload_failed(msg.clone());
                    Err(msg)
                }
            },
            Request::SetConfig {
                dotted_key,
                toml_value,
                persist,
            } => {
                if persist {
                    match self.persist_settings(&[(&dotted_key, &toml_value)]) {
                        Ok(validated) => {
                            self.apply_validated_config(validated);
                            Ok(Response::Handled)
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            self.core.ipc.mark_config_reload_failed(msg.clone());
                            Err(msg)
                        }
                    }
                } else {
                    let base_toml = match self.core.ephemeral_config_toml.clone() {
                        Some(cached) => cached,
                        None => fs::read_to_string(&self.core.config_path).unwrap_or_default(),
                    };
                    let updated_toml =
                        set_dotted_key_preserving_format(&base_toml, &dotted_key, &toml_value)
                            .map_err(|err| err.to_string())?;
                    let validated = parse_and_validate_str(&updated_toml, &self.core.config_path)
                        .map_err(|err| err.to_string())?;
                    self.core.ephemeral_config_toml = Some(updated_toml);
                    self.apply_validated_config(validated);
                    self.core.ipc.mark_config_reloaded();
                    Ok(Response::Handled)
                }
            }
            Request::ApplyTheme(theme) => {
                self.core.wallpaper_accent = None;
                self.core.clock.sync_live();
                let now = self.core.clock.animation_now();
                let target_pal =
                    crate::state::theme_to_anim_palette(&theme, self.core.config.background_color);
                let anims_cfg = &self.core.config.animations;
                let fade_dur =
                    std::time::Duration::from_millis(u64::from(anims_cfg.fade.duration_ms));
                let fade_curve =
                    CubicBezier::from_name_or_map(&anims_cfg.fade.curve, &anims_cfg.curves);
                if anims_cfg.enabled && !fade_dur.is_zero() {
                    self.core
                        .theme_anim
                        .retarget(target_pal, now, fade_dur, fade_curve);
                } else {
                    self.core.theme_anim.snap_to(target_pal);
                }

                if theme.is_dark != self.core.active_theme.is_dark
                    && let Backend::Tty(tty) = &mut self.backend
                {
                    for surface in tty
                        .devices
                        .values_mut()
                        .flat_map(|dev| dev.surfaces.values_mut())
                    {
                        surface.cursor_buffer = crate::render::create_default_cursor_buffer(
                            f64::from(surface.cursor_scale_milli) / 1000.0,
                            theme.is_dark,
                        );
                    }
                }
                if self.core.active_theme != theme {
                    for rt in self.core.outputs.values_mut() {
                        rt.blur_state.invalidate_profile();
                    }
                }
                self.core.active_theme = theme;
                self.mark_full_redraw();
                self.core.ipc.mark_theme_changed();
                self.sync_layout_and_focus();
                Ok(Response::Handled)
            }
            Request::EventStream => Ok(Response::Handled),
        }
    }

    /// Keep already visible workspaces on their outputs. Switching to the
    /// current workspace could trigger automatic back-and-forth.
    pub(crate) fn expose_workspace(&mut self, ws_id: WorkspaceId) {
        let layout = &mut self.core.layout;
        let Some(ws) = layout.workspaces.get(ws_id) else {
            return;
        };
        match &ws.kind {
            WorkspaceKind::Regular(num) => {
                if let Some((&out, _)) = layout
                    .monitors
                    .iter()
                    .find(|(_, m)| m.active_workspace == ws_id)
                {
                    layout.focused_output = Some(out);
                    layout.active_special_workspace = None;
                } else {
                    layout.apply(LayoutOp::SwitchWorkspace {
                        output: None,
                        index: *num,
                    });
                }
            }
            WorkspaceKind::Special(name) if layout.active_special_workspace != Some(ws_id) => {
                layout.apply(LayoutOp::ToggleSpecialWorkspace { name: name.clone() });
            }
            WorkspaceKind::Special(_) => {}
        }
    }

    pub(crate) fn execute_ipc_dispatch(&mut self, action: Action) -> Result<(), String> {
        match action {
            Action::Focus(dir) => {
                self.core.focused_on_demand_layer = None;
                self.core
                    .layout
                    .apply(LayoutOp::FocusDirection(map_ipc_direction(dir)));
                self.sync_layout_and_focus();
                Ok(())
            }
            Action::FocusWindow { id } => {
                let win_id = self
                    .find_window_by_raw_id(id)
                    .ok_or_else(|| format!("no mapped window with id {id}"))?;
                if self.core.minimized.contains_key(&win_id) {
                    return self.restore_minimized(win_id);
                }
                self.core.focused_on_demand_layer = None;
                if let Some(ws_id) = self.core.layout.window_workspace(&win_id) {
                    self.expose_workspace(ws_id);
                }
                self.core
                    .layout
                    .apply(LayoutOp::FocusWindow { window: win_id });
                self.sync_layout_and_focus();
                Ok(())
            }
            Action::Swap(dir) => {
                self.core
                    .layout
                    .apply(LayoutOp::SwapDirection(map_ipc_direction(dir)));
                self.sync_layout_and_focus();
                Ok(())
            }
            Action::Resize { dx, dy } => {
                if !dx.is_finite() || !dy.is_finite() {
                    return Err(String::from("resize deltas must be finite"));
                }
                self.core.layout.apply(LayoutOp::ResizeActive { dx, dy });
                self.sync_layout_and_focus();
                Ok(())
            }
            Action::MinimizeFocused | Action::CloseActive if self.core.dismiss_launcher() => Ok(()),
            Action::MinimizeFocused => {
                let id = self.core.focused_window.ok_or("no focused window")?;
                self.minimize_window(id)
            }
            Action::RestoreMinimized { id } => {
                let window = self.minimized_id(id)?;
                self.restore_minimized(window)
            }
            Action::CloseMinimized { id } => {
                let window = self.minimized_id(Some(id))?;
                self.request_window_close(window);
                Ok(())
            }
            Action::CloseActive => {
                if let Some(win_id) = self.core.focused_window {
                    self.request_window_close(win_id);
                }
                Ok(())
            }
            Action::CloseWindow { id } => {
                let win_id = self
                    .find_window_by_raw_id(id)
                    .ok_or_else(|| format!("no window with id {id}"))?;
                self.request_window_close(win_id);
                Ok(())
            }
            Action::ToggleSticky | Action::ToggleAlwaysOnTop => {
                self.toggle_window_flag(matches!(action, Action::ToggleSticky))
            }
            Action::Snap(target) => {
                let id = self.core.focused_window.ok_or("no focused window")?;
                self.snap_window(id, target)
            }
            Action::ToggleFloating => {
                if let Some(id) = self.core.focused_window {
                    self.toggle_window_floating(id);
                }
                Ok(())
            }
            Action::ToggleFullscreen => {
                if let Some(win_id) = self
                    .core
                    .focused_window
                    .filter(|&id| self.core.is_workspace_window(id))
                {
                    self.core.layout.apply(LayoutOp::SetMode {
                        window: win_id,
                        mode: TargetMode::ToggleFullscreen,
                    });
                    self.sync_layout_and_focus();
                }
                Ok(())
            }
            Action::ToggleWorkspaceMode => {
                let id = self.core.resolve_workspace_id(None)?;
                self.set_workspace_mode(id, Some(self.core.workspace_mode(id).toggled()));
                Ok(())
            }
            Action::SetWorkspaceMode { id, mode } => {
                let id = self.core.resolve_workspace_id(id)?;
                self.set_workspace_mode(id, mode);
                Ok(())
            }
            Action::Workspace { index } => {
                if !(1..=10).contains(&index) {
                    return Err(format!("workspace `{index}` out of range 1..=10"));
                }
                self.core.focused_on_demand_layer = None;
                self.apply_workspace_layout_op_animated(LayoutOp::SwitchWorkspace {
                    output: None,
                    index,
                });
                Ok(())
            }
            Action::MoveToWorkspace { index, follow } => {
                if !(1..=10).contains(&index) {
                    return Err(format!("workspace `{index}` out of range 1..=10"));
                }
                if let Some(win_id) = self.core.focused_window {
                    self.apply_workspace_layout_op_animated(LayoutOp::MoveWindowToWorkspace {
                        window: win_id,
                        target: WorkspaceTarget::Number(index),
                        follow,
                    });
                }
                Ok(())
            }
            Action::ToggleSpecial { name } => {
                self.core.focused_on_demand_layer = None;
                self.apply_workspace_layout_op_animated(LayoutOp::ToggleSpecialWorkspace { name });
                Ok(())
            }
            Action::MoveToSpecial { name, follow } => {
                if let Some(win_id) = self.core.focused_window {
                    self.apply_workspace_layout_op_animated(LayoutOp::MoveWindowToWorkspace {
                        window: win_id,
                        target: WorkspaceTarget::Special(name),
                        follow,
                    });
                }
                Ok(())
            }
            Action::Spawn { command } => {
                if command.is_empty() {
                    return Err(String::from("spawn command must not be empty"));
                }
                self.spawn_command(&command);
                Ok(())
            }
            Action::Submap { name } => {
                let norm = if name.trim().is_empty() {
                    String::from("default")
                } else {
                    String::from(name.trim())
                };
                self.core.active_submap.clone_from(&norm);
                self.core.ipc.mark_submap_changed(norm);
                Ok(())
            }
            Action::Dpms { state } => {
                let mut turned_off_ids = Vec::new();
                for (out_id, out_rt) in &mut self.core.outputs {
                    out_rt.dpms_on = match state {
                        DpmsAction::On => true,
                        DpmsAction::Off => false,
                        DpmsAction::Toggle => !out_rt.dpms_on,
                    };
                    if !out_rt.dpms_on {
                        turned_off_ids.push(out_id);
                    }
                }
                for out_id in turned_off_ids {
                    self.mark_output_presented_while_locked(out_id);
                }
                if matches!(self.backend, Backend::Tty(_)) {
                    crate::backend::tty::apply_tty_dpms_state(self);
                }
                self.refresh_idle_inhibition();
                self.notify_all_captures_dirty();
                self.core.ipc.mark_outputs_dirty();
                self.schedule_all_outputs_redraw();
                Ok(())
            }
            Action::Exit => {
                self.core.loop_signal.stop();
                Ok(())
            }
        }
    }

    fn minimized_id(&self, raw: Option<u64>) -> Result<WindowId, String> {
        self.core
            .minimized
            .keys()
            .rev()
            .find(|id| raw.is_none_or(|value| value == id.data().as_ffi()))
            .copied()
            .ok_or_else(|| "no matching minimized window".into())
    }

    pub(crate) fn refresh_logo(&self) {
        self.refresh_waybar(WaybarRefresh {
            telemetry: true,
            ..Default::default()
        });
    }

    fn refresh_waybar(&self, refresh: WaybarRefresh) {
        if cfg!(test) || self.core.ipc.socket_path.as_os_str().is_empty() {
            return;
        }
        let display = self.core.wayland_socket_name.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("waybar-refresh".into())
            .spawn(move || notify_waybar(&display, refresh))
        {
            tracing::warn!(%error, "Could not refresh Waybar");
        }
    }

    fn find_window_by_raw_id(&self, raw_id: u64) -> Option<WindowId> {
        self.core
            .windows
            .keys()
            .find(|k| k.data().as_ffi() == raw_id)
    }

    /// Coalesces and emits all pending state changes accumulated during the current `calloop` tick
    /// (`02_WM_SPEC.md` §5.3). Executes in $O(1)$ with zero serialization if 0 `EventStream`
    /// subscribers are connected.
    pub fn flush_coalesced_ipc_events(&mut self) {
        let current_focus_raw = self.core.focused_window.map(|id| id.data().as_ffi());

        // Coalesce mode changes, workspace switches and focus crossing outputs, even
        // when no client is subscribed to the event stream.
        let active = self.core.active_workspace_id();
        let modes = &mut self.core.workspace_modes;
        let mode_dirty = modes.refresh_pending || modes.last_active != active;
        if mode_dirty {
            modes.refresh_pending = false;
            modes.last_active = active;
            self.core.ipc.mark_workspaces_dirty();
        }
        let minimized_dirty = std::mem::take(&mut self.core.ipc.pending.minimized_dirty);
        if mode_dirty || minimized_dirty {
            self.refresh_waybar(WaybarRefresh {
                modes: mode_dirty,
                minimized: minimized_dirty,
                ..Default::default()
            });
        }

        // Detect active workspace changes across monitors cleanly at end of tick.
        let mut ws_switch_to_emit: Option<(u64, String, String, bool)> = None;
        for (&out_id, mon) in &self.core.layout.monitors {
            let prev = self
                .core
                .ipc
                .last_emitted_active_ws_per_output
                .insert(out_id, mon.active_workspace);
            if prev != Some(mon.active_workspace) {
                self.core.ipc.pending.workspaces_dirty = true;
                if let Some(out_rt) = self.core.outputs.get(out_id)
                    && let Some(ws) = self.core.layout.workspaces.get(mon.active_workspace)
                {
                    ws_switch_to_emit = Some((
                        mon.active_workspace.data().as_ffi(),
                        workspace_display_name(&ws.kind),
                        out_rt.output.name(),
                        self.core.layout.focused_output == Some(out_id),
                    ));
                }
            }
        }
        self.core
            .ipc
            .last_emitted_active_ws_per_output
            .retain(|oid, _| self.core.layout.monitors.contains_key(oid));

        if let Some(act) = ws_switch_to_emit {
            self.core.ipc.pending.activated_workspace = Some(act);
        }

        let focus_delta = (current_focus_raw != self.core.ipc.last_emitted_focus).then(|| {
            self.core.ipc.last_emitted_focus = current_focus_raw;
            current_focus_raw
        });

        let submap_delta = if self.core.active_submap != self.core.ipc.last_emitted_submap {
            self.core
                .ipc
                .last_emitted_submap
                .clone_from(&self.core.active_submap);
            Some(self.core.active_submap.clone())
        } else {
            self.core.ipc.pending.submap_changed.take()
        };

        if !self.core.ipc.has_event_subscribers() {
            self.core.ipc.pending.clear();
            return;
        }

        let loop_handle = self.core.loop_handle.clone();
        let mut batch: Vec<Event> = Vec::new();

        if self.core.ipc.pending.outputs_dirty {
            batch.push(Event::OutputsChanged {
                outputs: self.build_ipc_outputs(),
            });
        }
        if self.core.ipc.pending.workspaces_dirty {
            batch.push(Event::WorkspacesChanged {
                workspaces: self.build_ipc_workspaces(),
            });
        }
        if let Some((id, name, output, focused)) = self.core.ipc.pending.activated_workspace.take()
        {
            batch.push(Event::WorkspaceActivated {
                id,
                name,
                output,
                focused,
            });
        }

        if self.core.ipc.pending.windows_full_dirty {
            batch.push(Event::WindowsChanged {
                windows: self.build_ipc_windows(),
            });
        } else {
            let changed: Vec<WindowId> = self
                .core
                .ipc
                .pending
                .changed_windows
                .iter()
                .copied()
                .collect();
            for win_id in changed {
                if let Some(info) = self.build_single_ipc_window(win_id) {
                    batch.push(Event::WindowOpenedOrChanged { window: info });
                }
            }
        }

        for &closed_id in &self.core.ipc.pending.closed_windows {
            batch.push(Event::WindowClosed { id: closed_id });
        }

        if let Some(new_foc) = focus_delta {
            batch.push(Event::WindowFocusChanged { id: new_foc });
        }

        for (&id, &urgent) in &self.core.ipc.pending.urgency_changes {
            batch.push(Event::WindowUrgencyChanged { id, urgent });
        }

        if self.core.ipc.pending.theme_dirty {
            batch.push(Event::ThemeChanged {
                theme: self.core.active_theme.clone(),
            });
        }

        if let Some((layout_name, index)) = self.core.ipc.pending.kb_layout_changed.take() {
            batch.push(Event::KeyboardLayoutChanged { layout_name, index });
        }

        if let Some(name) = submap_delta {
            batch.push(Event::SubmapChanged { name });
        }

        if let Some(outcome) = self.core.ipc.pending.config_outcome.take() {
            match outcome {
                Ok(()) => batch.push(Event::ConfigReloaded),
                Err(error) => batch.push(Event::ConfigReloadFailed { error }),
            }
        }

        self.core.ipc.pending.clear();

        for evt in &batch {
            self.core.ipc.broadcast_event(evt, &loop_handle);
        }
    }

    // -------------------------------------------------------------------------
    // Centralized `soopr-core` + `Wayland` -> `soopr-ipc` DTO Mappers (`Rule #3`)
    // -------------------------------------------------------------------------

    #[must_use]
    pub fn build_ipc_outputs(&self) -> Vec<OutputInfo> {
        let mut list = Vec::with_capacity(self.core.outputs.len());

        for (out_id, out_rt) in &self.core.outputs {
            let props = out_rt.output.physical_properties();
            let (phys_w, phys_h, refresh_mhz) = match out_rt.output.current_mode() {
                Some(m) => (m.size.w, m.size.h, m.refresh),
                None => (0, 0, 0),
            };
            let scale = out_rt.output.current_scale().fractional_scale();
            let mon = self.core.layout.monitors.get(&out_id);
            let logical_rect = mon.map_or_else(RectInfo::default, |m| to_rect_info(m.logical_rect));
            let working_area = self
                .core
                .layout
                .output_working_area(out_id)
                .map_or(logical_rect, to_rect_info);
            let active_ws_id = mon.map(|m| m.active_workspace);
            let active_ws_name = active_ws_id
                .and_then(|wid| self.core.layout.workspaces.get(wid))
                .map(|ws| workspace_display_name(&ws.kind));

            list.push(OutputInfo {
                id: out_id.data().as_ffi(),
                name: out_rt.output.name(),
                make: props.make,
                model: props.model,
                serial_number: props.serial_number,
                physical_width_px: phys_w,
                physical_height_px: phys_h,
                refresh_mhz,
                scale,
                logical_rect,
                working_area,
                active_workspace_id: active_ws_id.map(|wid| wid.data().as_ffi()),
                active_workspace_name: active_ws_name,
                focused: self.core.layout.focused_output == Some(out_id),
                dpms_on: out_rt.dpms_on,
            });
        }

        list
    }

    fn build_workspace_modes(&self) -> WorkspaceModes {
        let core = &self.core;
        let active = core.active_workspace_id();
        let workspaces = core
            .layout
            .numbered_workspaces
            .values()
            .chain(core.layout.special_workspaces.values())
            .filter_map(|&id| {
                let ws = core.layout.workspaces.get(id)?;
                let mut workspace_windows = 0;
                let mut popup_windows = 0;
                for window in ws
                    .elements
                    .keys()
                    .filter_map(|wid| core.windows.get(*wid))
                    .filter(|w| w.is_mapped)
                {
                    match window.tier {
                        soopr_config::schema::WindowTier::Workspace => workspace_windows += 1,
                        soopr_config::schema::WindowTier::Popup => popup_windows += 1,
                    }
                }
                Some(WorkspaceModeInfo {
                    id: id.data().as_ffi(),
                    name: workspace_display_name(&ws.kind),
                    active: Some(id) == active,
                    effective_mode: core.workspace_mode(id),
                    mode_override: core.workspace_override(id),
                    workspace_windows,
                    popup_windows,
                })
            })
            .collect();
        WorkspaceModes {
            default_mode: core.default_workspace_mode(),
            workspaces,
        }
    }

    #[must_use]
    pub fn build_ipc_workspaces(&self) -> Vec<WorkspaceInfo> {
        let mut list = Vec::with_capacity(self.core.layout.workspaces.len());

        for (&num, &ws_id) in &self.core.layout.numbered_workspaces {
            if let Some(info) = self.build_single_workspace_info(ws_id, Some(num)) {
                list.push(info);
            }
        }
        for (_, &ws_id) in &self.core.layout.special_workspaces {
            if let Some(info) = self.build_single_workspace_info(ws_id, None) {
                list.push(info);
            }
        }

        list
    }

    fn build_single_workspace_info(
        &self,
        ws_id: WorkspaceId,
        index: Option<u8>,
    ) -> Option<WorkspaceInfo> {
        let ws = self.core.layout.workspaces.get(ws_id)?;
        let is_special = ws.kind.is_special();

        let owning_out_id = if is_special {
            (self.core.layout.active_special_workspace == Some(ws_id))
                .then_some(self.core.layout.focused_output)
                .flatten()
        } else {
            self.core
                .layout
                .monitors
                .iter()
                .find_map(|(&oid, mon)| (mon.active_workspace == ws_id).then_some(oid))
        };

        let output_name = owning_out_id
            .and_then(|oid| self.core.outputs.get(oid))
            .map(|rt| rt.output.name());

        let is_active = if is_special {
            self.core.layout.active_special_workspace == Some(ws_id)
        } else {
            owning_out_id.is_some()
        };

        let is_focused = if is_special {
            self.core.layout.active_special_workspace == Some(ws_id)
        } else {
            owning_out_id.is_some()
                && owning_out_id == self.core.layout.focused_output
                && self.core.layout.active_special_workspace.is_none()
        };

        let is_urgent = ws.elements.keys().any(|&wid| {
            self.core
                .windows
                .get(wid)
                .is_some_and(|w| w.is_mapped && w.is_urgent)
        });

        Some(WorkspaceInfo {
            id: ws_id.data().as_ffi(),
            name: workspace_display_name(&ws.kind),
            index,
            is_special,
            output: output_name,
            is_active,
            is_focused,
            is_urgent,
            window_count: ws.elements.len(),
            focused_window_id: ws.focused_window.map(|wid| wid.data().as_ffi()),
        })
    }

    #[must_use]
    pub fn build_ipc_windows(&self) -> Vec<WindowInfo> {
        let mut list = Vec::with_capacity(self.core.windows.len());
        for win_id in self.core.windows.keys() {
            if let Some(info) = self.build_single_ipc_window(win_id) {
                list.push(info);
            }
        }
        list
    }

    #[must_use]
    pub fn build_ipc_active_window(&self) -> Option<WindowInfo> {
        let win_id = self.core.focused_window?;
        self.build_single_ipc_window(win_id)
    }

    #[must_use]
    pub fn build_single_ipc_window(&self, win_id: WindowId) -> Option<WindowInfo> {
        let win = self.core.windows.get(win_id)?;
        if !win.is_mapped {
            return None;
        }

        let ws_id = win
            .workspace
            .or_else(|| self.core.layout.window_workspace(&win_id));
        let ws_name = ws_id
            .and_then(|wid| self.core.layout.workspaces.get(wid))
            .map(|ws| workspace_display_name(&ws.kind));
        let output_name = ws_id
            .and_then(|wid| {
                if self.core.layout.active_special_workspace == Some(wid) {
                    self.core.layout.focused_output
                } else {
                    self.core
                        .layout
                        .monitors
                        .iter()
                        .find_map(|(&oid, mon)| (mon.active_workspace == wid).then_some(oid))
                }
            })
            .and_then(|oid| self.core.outputs.get(oid))
            .map(|rt| rt.output.name());

        let (tag, description, icon_name) =
            compositor::with_states(win.toplevel.wl_surface(), |states| {
                let (t, d) = states
                    .data_map
                    .get::<XdgToplevelTagSurfaceData>()
                    .map(|td| {
                        (
                            td.tag().map(|s| s.to_string()),
                            td.description().map(|s| s.to_string()),
                        )
                    })
                    .unwrap_or((None, None));
                let mut icon_guard = states.cached_state.get::<ToplevelIconCachedState>();
                let icon = icon_guard.current().icon_name().map(str::to_owned);
                (t, d, icon)
            });

        let mode = match win.mode {
            WindowMode::Tiled => WindowModeInfo::Tiled,
            WindowMode::Floating => WindowModeInfo::Floating,
            WindowMode::Fullscreen { .. } => WindowModeInfo::Fullscreen,
        };

        Some(WindowInfo {
            id: win_id.data().as_ffi(),
            app_id: win.app_id.clone(),
            title: win.title.clone(),
            tag,
            description,
            icon_name,
            workspace: ws_name.clone(),
            sticky: win.sticky,
            always_on_top: win.always_on_top,
            minimized: self.core.minimized.contains_key(&win_id),
            floating: mode == WindowModeInfo::Floating,
            focused: self.core.focused_window == Some(win_id),
            workspace_id: ws_id.map(|wid| wid.data().as_ffi()),
            workspace_name: ws_name,
            output: output_name,
            mode,
            rect: to_rect_info(win.render_rect),
            is_focused: self.core.focused_window == Some(win_id),
            is_urgent: win.is_urgent,
            is_mapped: win.is_mapped,
        })
    }

    #[must_use]
    pub fn build_ipc_layers(&self) -> Vec<LayerInfo> {
        let mut list = Vec::new();
        let current_kb_focus = self.core.keyboard.current_focus();

        for (_, out_rt) in &self.core.outputs {
            let out_name = out_rt.output.name();
            let mapped_layers: Vec<smithay::desktop::LayerSurface> = {
                let map = layer_map_for_output(&out_rt.output);
                let collected: Vec<_> = map.layers().cloned().collect();
                drop(map);
                collected
            };

            for layer in mapped_layers {
                if !surface_has_standard_or_fast_buffer(layer.wl_surface()) {
                    continue;
                }
                let cached = layer.cached_state();
                let level = match cached.layer {
                    WlrLayer::Background => LayerLevelInfo::Background,
                    WlrLayer::Bottom => LayerLevelInfo::Bottom,
                    WlrLayer::Top => LayerLevelInfo::Top,
                    WlrLayer::Overlay => LayerLevelInfo::Overlay,
                };
                let interactivity = match cached.keyboard_interactivity {
                    KeyboardInteractivity::None => LayerInteractivityInfo::None,
                    KeyboardInteractivity::Exclusive => LayerInteractivityInfo::Exclusive,
                    KeyboardInteractivity::OnDemand => LayerInteractivityInfo::OnDemand,
                };
                let exclusive_zone: i32 = cached.exclusive_zone.into();
                let rect = main_layer_surface_logical_rect(&out_rt.output, &layer);
                let is_focused =
                    current_kb_focus.as_ref() == Some(&KeyboardFocusTarget::Layer(layer.clone()));

                list.push(LayerInfo {
                    output: out_name.clone(),
                    namespace: layer.namespace().to_owned(),
                    layer: level,
                    keyboard_interactivity: interactivity,
                    exclusive_zone,
                    rect: to_rect_info(rect),
                    is_focused,
                });
            }
        }

        list
    }
}

#[inline]
const fn map_ipc_direction(dir: IpcDirection) -> Direction {
    match dir {
        IpcDirection::Left => Direction::Left,
        IpcDirection::Right => Direction::Right,
        IpcDirection::Up => Direction::Up,
        IpcDirection::Down => Direction::Down,
    }
}

#[inline]
const fn to_rect_info(r: LogicalRect) -> RectInfo {
    RectInfo {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

fn workspace_display_name(kind: &WorkspaceKind) -> String {
    match kind {
        WorkspaceKind::Regular(n) => n.to_string(),
        WorkspaceKind::Special(name) => format!("special:{name}"),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::{fs::PermissionsExt, net::UnixStream},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use smithay::reexports::calloop::EventLoop;
    use soopr_ipc::{Event, Reply, Request, Response, ThemeGpuUniforms, encode_ndjson_line};

    use super::{IpcClient, IpcServerState, MAX_CONCURRENT_IPC_CLIENTS, MAX_QUEUED_EVENTS};
    use crate::state::State;

    #[test]
    fn waybar_requires_a_handler_for_each_realtime_signal() {
        let mode = libc::SIGRTMIN() + 8;
        let minimized = libc::SIGRTMIN() + 9;
        let caffeine = libc::SIGRTMIN() + 10;
        let logo = libc::SIGRTMIN() + 11;
        for (sig, other) in [
            (mode, minimized),
            (minimized, mode),
            (caffeine, minimized),
            (logo, caffeine),
        ] {
            let bit = 1u64 << (sig - 1);
            for invalid in [
                "",
                "SigCgt: 0",
                "SigCgt: invalid",
                "SigIgn: ffffffffffffffff",
            ] {
                assert!(!super::signal_caught(invalid, sig));
            }
            let status = format!("Name:\twaybar\nSigCgt:\t{bit:016x}\n");
            assert!(super::signal_caught(&status, sig));
            assert!(!super::signal_caught(&status, other));
        }
        for invalid in [-1, 0, 65] {
            assert!(!super::signal_caught("SigCgt: ffffffffffffffff", invalid));
        }
    }

    fn temp_sock_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "soopr-ipc-test-{tag}-{}-{nanos}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn dock_commands_preserve_comments_flags_and_runtime_profile()
    -> Result<(), Box<dyn std::error::Error>> {
        use soopr_config::schema::LiquidLevel;
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let path = temp_sock_path("dock");
        std::fs::write(
            &path,
            "[dock]\nenabled = false # keep\npinned_apps = ['kitty']\n",
        )?;
        state.core.config_path = path.clone();
        state.execute_ipc_request(Request::ReloadConfig)?;
        assert_eq!(
            state.execute_ipc_request(Request::DockStatus)?,
            Response::DockStatus { active: false }
        );
        state.execute_ipc_request(Request::DockSetMode {
            mode: "always_visible".into(),
            persist: true,
        })?;
        assert!(state.core.ipc.pending.minimized_dirty);
        assert_eq!(
            state.execute_ipc_request(Request::DockStatus)?,
            Response::DockStatus { active: true }
        );
        for (profile, expected) in [
            ("ultra", LiquidLevel::Full),
            ("performance", LiquidLevel::Full),
            ("balanced", LiquidLevel::Subtle),
            ("power_saver", LiquidLevel::Off),
        ] {
            state.set_profile(profile.into(), false)?;
            assert_eq!(
                state.core.performance.liquid_level(&state.core.config),
                expected
            );
        }
        for name in ["example", "Example.desktop"] {
            state.execute_ipc_request(Request::DockPin {
                app_id: name.into(),
                persist: false,
            })?;
        }
        assert_eq!(state.core.config.dock.pinned_apps, ["kitty", "example"]);
        assert_eq!(state.core.config.performance.profile, "power_saver");
        assert!(!std::fs::read_to_string(&path)?.contains("example"));
        state.execute_ipc_request(Request::DockUnpin {
            app_id: "kitty".into(),
            persist: true,
        })?;
        let saved = std::fs::read_to_string(&path)?;
        assert!(saved.contains("# keep") && saved.contains("example") && !saved.contains("kitty"));
        assert!(
            state
                .execute_ipc_request(Request::DockPin {
                    app_id: "../bad".into(),
                    persist: true
                })
                .is_err()
        );
        state.core.ipc.pending.minimized_dirty = false;
        state.execute_ipc_request(Request::DockSetMode {
            mode: "off".into(),
            persist: false,
        })?;
        assert!(state.core.ipc.pending.minimized_dirty);
        assert_eq!(
            state.execute_ipc_request(Request::DockStatus)?,
            Response::DockStatus { active: false }
        );
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn native_actions_use_xdg_minimize_restore_and_automatic_osd()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::shell::dock::{Action as DockAction, App, Target};
        let Desktop { mut state, id, .. } = desktop()?;
        let mut app = App {
            name: "kitty".into(),
            pinned: true,
            window: Some(Target {
                id,
                focused: true,
                minimized: false,
                sticky: false,
                top: false,
            }),
        };
        state.dock_action(&app, app.click())?;
        assert!(state.core.minimized.contains_key(&id));
        let win = app.window.as_mut().ok_or("window")?;
        win.focused = false;
        win.minimized = true;
        state.dock_action(&app, DockAction::Sticky)?;
        state.dock_action(&app, DockAction::Top)?;
        state.dock_action(&app, app.click())?;
        assert_eq!(state.core.focused_window, Some(id));
        assert!(
            state
                .core
                .windows
                .get(id)
                .is_some_and(|w| w.sticky && w.always_on_top)
        );
        assert!(!state.core.minimized.contains_key(&id));
        state.execute_ipc_request(Request::Dispatch(Action::ToggleWorkspaceMode))?;
        assert_eq!(
            state
                .core
                .osd
                .pill
                .as_ref()
                .map(|p| p.message.value.as_str()),
            Some("Floating")
        );
        for enabled in [true, false] {
            assert_eq!(
                state.execute_ipc_request(Request::CaffeineToggle)?,
                Response::CaffeineStatus { enabled }
            );
            assert_eq!(state.core.idle.effective_inhibited, enabled);
            assert_eq!(
                state.core.osd.pill.as_ref().map(|p| p.message.kind),
                Some(soopr_ipc::OsdKind::Caffeine)
            );
        }
        Ok(())
    }

    #[test]
    fn persisted_controls_survive_reload_without_saving_other_live_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        use soopr_ipc::NightLightAction::{On, Toggle};
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let path = temp_sock_path("controls");
        let initial = "[performance]\nprofile = 'auto' # keep tier\n[night_light]\nenabled = false # keep flag\n[clock]\nuse_24h = true # keep clock\n";
        std::fs::write(&path, initial)?;
        state.core.config_path = path.clone();
        state.execute_ipc_request(Request::ReloadConfig)?;
        // Legacy NDJSON defaults to a live-only change.
        state.execute_ipc_request(serde_json::from_str(
            r#"{"cmd":"perf_set","args":{"profile":"ultra"}}"#,
        )?)?;
        state.execute_ipc_request(Request::NightLightSet {
            state: On,
            temperature_k: Some(3111),
            persist: false,
        })?;
        assert_eq!(std::fs::read_to_string(&path)?, initial);
        // The current profile can be persisted even if no runtime change is needed.
        state.execute_ipc_request(Request::PerfSet {
            profile: "ultra".into(),
            persist: true,
        })?;
        assert_eq!(state.core.config.night_light.temperature_k, 3111);
        assert!(!std::fs::read_to_string(&path)?.contains("3111"));
        state.execute_ipc_request(Request::NightLightSet {
            state: Toggle,
            temperature_k: Some(3700),
            persist: true,
        })?;
        state.execute_ipc_request(Request::NightLightSet {
            state: Toggle,
            temperature_k: None,
            persist: true,
        })?;
        let saved = std::fs::read_to_string(&path)?;
        for comment in ["# keep tier", "# keep flag", "use_24h = true # keep clock"] {
            assert!(saved.contains(comment));
        }
        state.execute_ipc_request(Request::ReloadConfig)?;
        assert_eq!(state.core.config.performance.profile, "ultra");
        assert!(state.core.config.night_light.enabled);
        assert_eq!(state.core.config.night_light.temperature_k, 3700);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn pointer_settings_apply_on_persist_and_reload() -> Result<(), Box<dyn std::error::Error>> {
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let path = temp_sock_path("pointer");
        std::fs::write(&path, "[input]\n# keep pointer preferences\n")?;
        state.core.config_path = path.clone();
        for size in [300, 450, 1000] {
            state.execute_ipc_request(Request::SetConfig {
                dotted_key: "input.shake_cursor_max_size".into(),
                toml_value: size.to_string(),
                persist: true,
            })?;
            assert_eq!(state.core.config.input.shake_cursor_max_size, size);
            state.execute_ipc_request(Request::ReloadConfig)?;
            assert_eq!(state.core.config.input.shake_cursor_max_size, size);
        }
        for size in [24, 48, 34] {
            state.execute_ipc_request(Request::SetConfig {
                dotted_key: "theme.cursor_size".into(),
                toml_value: size.to_string(),
                persist: true,
            })?;
            state.execute_ipc_request(Request::ReloadConfig)?;
            assert_eq!(state.core.config.theme.cursor_size, Some(size));
            let mut cmd = std::process::Command::new("test");
            state.apply_session_env(&mut cmd);
            assert!(cmd.get_envs().any(|(key, val)| key == "XCURSOR_SIZE"
                && val.and_then(|s| s.to_str()) == Some(size.to_string().as_str())));
        }
        for (key, value) in [
            ("accel_speed", "-0.5"),
            ("scroll_factor_touchpad", "2.5"),
            ("natural_scroll", "true"),
        ] {
            state.execute_ipc_request(Request::SetConfig {
                dotted_key: format!("input.{key}"),
                toml_value: value.into(),
                persist: true,
            })?;
        }
        for key in ["input.accel_speed", "input.accel_speed_touchpad"] {
            for literal in ["-1", "1.0", "-0.0", "0", "0.25", "-0.5"] {
                state.execute_ipc_request(Request::SetConfig {
                    dotted_key: key.into(),
                    toml_value: literal.into(),
                    persist: true,
                })?;
                let input = &state.core.config.input;
                let speed = if key.ends_with("touchpad") {
                    input.accel_speed_touchpad
                } else {
                    input.accel_speed
                };
                assert_eq!(speed, literal.parse::<f64>()?);
                if speed == 0. {
                    assert!(speed.is_sign_positive());
                }
            }
            let before = std::fs::read(&path)?;
            for literal in ["1.01", "-1.1", "nan", "inf", "'bad'"] {
                assert!(
                    state
                        .execute_ipc_request(Request::SetConfig {
                            dotted_key: key.into(),
                            toml_value: literal.into(),
                            persist: true,
                        })
                        .is_err()
                );
                assert_eq!(std::fs::read(&path)?, before);
            }
        }
        assert_eq!(state.core.config.input.accel_speed, -0.5);
        assert_eq!(state.core.config.input.scroll_factor_touchpad, 2.5);
        assert!(state.core.config.input.natural_scroll);
        state.execute_ipc_request(Request::ReloadConfig)?;
        assert_eq!(state.core.config.input.accel_speed_touchpad, -0.5);
        assert_eq!(state.core.config.input.scroll_factor_touchpad, 2.5);
        assert!(std::fs::read_to_string(&path)?.contains("# keep pointer preferences"));
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn bad_config_does_not_partially_apply_persistent_controls()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let path = temp_sock_path("broken");
        state.core.config_path = path.clone();
        let before = state.core.config.clone();
        std::fs::write(&path, "broken = [")?;
        for request in [
            Request::PerfSet {
                profile: "balanced".into(),
                persist: true,
            },
            Request::NightLightSet {
                state: soopr_ipc::NightLightAction::Toggle,
                temperature_k: Some(3000),
                persist: true,
            },
        ] {
            assert!(state.execute_ipc_request(request).is_err());
            assert_eq!(before, state.core.config);
            assert_eq!(std::fs::read_to_string(&path)?, "broken = [");
        }
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn caffeine_status_tracks_toggles_without_host_logind() -> Result<(), String> {
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        for enabled in [false, true, false] {
            let expected = Response::CaffeineStatus { enabled };
            if state.core.idle.caffeine != enabled {
                assert_eq!(
                    state.execute_ipc_request(Request::CaffeineToggle)?,
                    expected
                );
            }
            assert_eq!(
                state.execute_ipc_request(Request::CaffeineStatus)?,
                expected
            );
            assert_eq!(
                state.core.protocols.idle_notifier_state.is_inhibited(),
                enabled
            );
            assert!(state.core.idle.sleep_block.is_none());
        }
        Ok(())
    }

    #[test]
    fn live_controls_round_trip_and_invalid_inputs_leave_state_alone() -> Result<(), String> {
        use soopr_ipc::NightLightAction::{On, Toggle};
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        for (profile, passes, factor) in [
            ("power_saver", 1, 4),
            ("ultra", 5, 1),
            ("performance", 4, 2),
            ("balanced", 3, 4),
            ("auto", 3, 4),
        ] {
            let req = Request::PerfSet {
                persist: false,
                profile: profile.into(),
            };
            let wire = encode_ndjson_line(&req).map_err(|err| err.to_string())?;
            state.execute_ipc_request(
                serde_json::from_slice(&wire).map_err(|err| err.to_string())?,
            )?;
            let Response::PerfStatus(s) = state.execute_ipc_request(Request::PerfStatus)? else {
                return Err("expected profile".into());
            };
            assert_eq!(s.profile, profile);
            assert_eq!((s.blur_passes, s.blur_scale), (passes, factor));
        }
        assert!(
            state
                .execute_ipc_request(Request::PerfSet {
                    persist: false,
                    profile: "invalid".into()
                })
                .is_err()
        );
        assert_eq!(state.core.config.performance.profile, "auto");
        state.execute_ipc_request(Request::NightLightSet {
            persist: false,
            state: On,
            temperature_k: Some(3250),
        })?;
        assert!(
            state
                .execute_ipc_request(Request::NightLightSet {
                    persist: false,
                    state: Toggle,
                    temperature_k: Some(2499)
                })
                .is_err()
        );
        for enabled in [true, false] {
            let Response::NightLightStatus(s) =
                state.execute_ipc_request(Request::NightLightStatus)?
            else {
                return Err("expected temperature".into());
            };
            assert_eq!((s.enabled, s.temperature_k), (enabled, 3250));
            state.execute_ipc_request(Request::NightLightSet {
                persist: false,
                state: Toggle,
                temperature_k: None,
            })?;
        }
        Ok(())
    }

    use soopr_core::id::{OutputId, WindowId};
    use soopr_ipc::Action;
    use std::io::Read;

    struct Desktop {
        _events: EventLoop<'static, State>,
        display: smithay::reexports::wayland_server::Display<State>,
        state: State,
        socket: UnixStream,
        id: WindowId,
        output: OutputId,
    }

    fn send(
        socket: &mut UnixStream,
        object: u32,
        opcode: u32,
        args: &[u32],
    ) -> std::io::Result<()> {
        let header = ((8 + args.len() as u32 * 4) << 16) | opcode;
        for word in [object, header].iter().chain(args) {
            socket.write_all(&word.to_ne_bytes())?;
        }
        Ok(())
    }
    fn word(stream: &mut impl Read) -> std::io::Result<u32> {
        let mut bytes = [0; 4];
        stream.read_exact(&mut bytes)?;
        Ok(u32::from_ne_bytes(bytes))
    }
    fn event(socket: &mut UnixStream) -> std::io::Result<(u32, u32, Vec<u8>)> {
        let object = word(socket)?;
        let header = word(socket)?;
        let mut payload = vec![0; ((header >> 16).saturating_sub(8)) as usize];
        socket.read_exact(&mut payload)?;
        Ok((object, header & 0xffff, payload))
    }

    fn unmapped_desktop(manager: Option<&[u8]>) -> Result<Desktop, Box<dyn std::error::Error>> {
        use slotmap::SlotMap;
        use soopr_core::{
            geometry::{LogicalRect, OutputScale},
            layout::LayoutOp,
        };
        use std::sync::Arc;
        let (_events, mut display, mut state) = State::new_headless_for_test()?;
        // Existing transition fixtures explicitly start tiled.
        Arc::make_mut(&mut state.core.config).workspace.default_mode = "tiling".into();
        let output = SlotMap::<OutputId, ()>::with_key().insert(());
        state.core.layout.apply(LayoutOp::AddOutput {
            id: output,
            logical_rect: LogicalRect::new(0., 0., 1000., 720.),
            scale: OutputScale::new(1.),
        });
        let (mut socket, server) = UnixStream::pair()?;
        socket.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        let _client = display
            .handle()
            .insert_client(server, Arc::new(crate::state::ClientState::default()))?;
        send(&mut socket, 1, 1, &[2])?; // wl_display.get_registry
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        let mut bindings = Vec::new();
        while bindings.len() < if manager.is_some() { 4 } else { 2 } {
            let (object, _, payload) = event(&mut socket)?;
            if object != 2 {
                continue;
            }
            let mut fields = payload.as_slice();
            let name = word(&mut fields)?;
            let len = word(&mut fields)?;
            let interface = fields.get(..len as usize).ok_or("malformed global")?;
            let id = match interface {
                b"wl_compositor\0" => 3,
                b"xdg_wm_base\0" => 4,
                interface if Some(interface) == manager => 8,
                b"wp_single_pixel_buffer_manager_v1\0" if manager.is_some() => 9,
                _ => continue,
            };
            let mut args = vec![name, len];
            for &chunk in fields
                .as_chunks::<4>()
                .0
                .iter()
                .take(len.div_ceil(4) as usize)
            {
                args.push(u32::from_ne_bytes(chunk));
            }
            args.extend([1, id]);
            bindings.push((id, args));
        }
        bindings.sort_by_key(|(id, _)| *id);
        for (id, args) in bindings {
            send(&mut socket, 2, 0, &args)?;
            if id == 4 {
                send(&mut socket, 3, 0, &[5])?; // wl_compositor.create_surface
                send(&mut socket, 4, 2, &[6, 5])?; // xdg_wm_base.get_xdg_surface
                send(&mut socket, 6, 1, &[7])?; // xdg_surface.get_toplevel
            }
        }
        display.dispatch_clients(&mut state)?;
        let id = state.core.windows.keys().next().ok_or("missing toplevel")?;
        Ok(Desktop {
            _events,
            display,
            state,
            socket,
            id,
            output,
        })
    }

    fn desktop() -> Result<Desktop, Box<dyn std::error::Error>> {
        use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
        use soopr_core::layout::{ElementInfo, LayoutOp};
        let mut desktop = unmapped_desktop(None)?;
        send(&mut desktop.socket, 5, 6, &[])?;
        let state = &mut desktop.state;
        desktop.display.dispatch_clients(state)?;
        // Supply the mapped layout entry without allocating a client GPU buffer.
        let id = desktop.id;
        let win = state.core.windows.get_mut(id).ok_or("missing toplevel")?;
        win.is_mapped = true;
        win.decoration = crate::shell::decorations::Decoration::Requested(Mode::ServerSide);
        win.app_id = "kitty".into();
        win.title = "Shell".into();
        state.core.layout.apply(LayoutOp::InsertTiled {
            window: id,
            info: ElementInfo::default(),
            target_ws: None,
        });
        state.sync_layout_and_focus();
        Ok(desktop)
    }

    impl Desktop {
        // Count actual protocol events through a wl_display.sync barrier,
        // including any extra configures queued before an ack.
        fn configures(&mut self) -> Result<(Vec<u32>, Vec<u32>), Box<dyn std::error::Error>> {
            send(&mut self.socket, 1, 0, &[12])?;
            self.display.dispatch_clients(&mut self.state)?;
            self.display.flush_clients()?;
            let (mut modes, mut serials) = (Vec::new(), Vec::new());
            loop {
                let (object, opcode, payload) = event(&mut self.socket)?;
                match (object, opcode) {
                    (10, 0) => modes.push(word(&mut payload.as_slice())?),
                    (6, 0) => serials.push(word(&mut payload.as_slice())?),
                    (12, 0) => return Ok((modes, serials)),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn initial_floating_viewport_mismatch_gets_one_correction()
    -> Result<(), Box<dyn std::error::Error>> {
        for mismatch in [false, true] {
            let mut d = unmapped_desktop(Some(b"wp_viewporter\0"))?;
            std::sync::Arc::make_mut(&mut d.state.core.config)
                .workspace
                .default_mode = "floating".into();
            d.state.core.rules = soopr_config::parse_and_validate_str(
                "[[window_rule]]\nmatch_app_id='.*'\nsize=[520,360]",
                std::path::Path::new("test.toml"),
            )?
            .rules;
            send(&mut d.socket, 8, 1, &[10, 5])?; // get_viewport
            send(&mut d.socket, 9, 1, &[11, 0, 0, 0, u32::MAX])?;
            send(&mut d.socket, 5, 6, &[])?;
            let (_, serials) = d.configures()?;
            let [initial] = serials.as_slice() else {
                return Err("initial configure".into());
            };
            let win = d.state.core.windows.get(d.id).ok_or("missing window")?;
            let size = win
                .toplevel
                .with_pending_state(|s| s.size)
                .ok_or("no client size")?;
            let (w, h) = (size.w as u32, size.h as u32);
            let (cw, ch) = if mismatch { (w + 200, h + 100) } else { (w, h) };
            send(&mut d.socket, 6, 4, &[*initial])?;
            send(&mut d.socket, 10, 2, &[cw, ch])?;
            send(&mut d.socket, 6, 3, &[0, 0, cw, ch])?;
            send(&mut d.socket, 5, 1, &[11, 0, 0])?;
            send(&mut d.socket, 5, 6, &[])?;
            let (_, correction) = d.configures()?;
            assert_eq!(correction.len(), usize::from(mismatch));
            if let Some(serial) = correction.first() {
                send(&mut d.socket, 6, 4, &[*serial])?;
            }
            // Even an uncooperative client cannot cause a configure loop.
            send(&mut d.socket, 5, 6, &[])?;
            assert!(d.configures()?.1.is_empty());
            send(&mut d.socket, 10, 2, &[w, h])?;
            send(&mut d.socket, 6, 3, &[0, 0, w, h])?;
            send(&mut d.socket, 5, 6, &[])?;
            assert!(d.configures()?.1.is_empty());
            let win = d.state.core.windows.get(d.id).ok_or("missing window")?;
            assert_eq!(win.last_acked_size, Some(size));
            assert_eq!(
                crate::render::window_geometry_rect(win.toplevel.wl_surface()).map(|g| g.size),
                Some(size)
            );
        }
        Ok(())
    }

    #[test]
    fn decoration_wire_is_quiet_across_commits_and_only_changes_on_transitions()
    -> Result<(), Box<dyn std::error::Error>> {
        use soopr_core::layout::WindowPlacement::{Floating, Tiled};
        for (app, legacy, dynamic) in [
            ("org.inkscape.Inkscape", true, false),
            ("org.kde.dolphin", false, false),
            ("firefox", false, true),
            ("org.mozilla.firefox", false, false),
        ] {
            let manager: &[u8] = if legacy {
                b"org_kde_kwin_server_decoration_manager\0"
            } else {
                b"zxdg_decoration_manager_v1\0"
            };
            let mut desktop = unmapped_desktop(Some(manager))?;
            if dynamic {
                desktop.state.core.placement_rules = soopr_config::parse_and_validate_str(
                    "[[window_rule]]\nmatch_app_id='^firefox$'\ndecoration='csd'",
                    std::path::Path::new("test.toml"),
                )?
                .placement_rules;
            }
            let socket = &mut desktop.socket;
            let mut bytes = app.as_bytes().to_vec();
            let mut args = vec![bytes.len() as u32 + 1];
            bytes.resize((bytes.len() + 1).next_multiple_of(4), 0);
            args.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(u32::from_ne_bytes),
            );
            send(socket, 7, 3, &args)?; // set_app_id
            if legacy {
                send(socket, 8, 0, &[10, 5])?;
            } else {
                send(socket, 8, 1, &[10, 7])?;
            }
            send(socket, 9, 1, &[11, 0, 0, 0, u32::MAX])?;
            send(socket, 5, 6, &[])?;
            let (modes, serials) = desktop.configures()?;
            assert_eq!(modes, [2], "{app}");
            let [initial] = serials.as_slice() else {
                return Err("expected one initial configure".into());
            };
            send(&mut desktop.socket, 6, 4, &[*initial])?;
            send(&mut desktop.socket, 6, 3, &[26, 23, 640, 420])?;
            send(&mut desktop.socket, 5, 1, &[11, 0, 0])?;
            send(&mut desktop.socket, 5, 6, &[])?;
            for (step, placement) in [Tiled, Floating, Tiled].into_iter().enumerate() {
                if step > 0 {
                    desktop.state.execute_ipc_dispatch(Action::ToggleFloating)?;
                }
                let (modes, serials) = desktop.configures()?;
                if step > 0 {
                    assert_eq!(serials.len(), 1);
                }
                if step > 0 && dynamic {
                    assert_eq!(modes, [if placement == Floating { 1 } else { 2 }]);
                } else {
                    assert!(modes.is_empty());
                }
                if let Some(serial) = serials.last() {
                    send(&mut desktop.socket, 6, 4, &[*serial])?;
                }
                let win = desktop
                    .state
                    .core
                    .windows
                    .get(desktop.id)
                    .ok_or("lost toplevel")?;
                assert!(win.is_mapped);
                assert_eq!(
                    desktop.state.core.layout.window_placement(&desktop.id),
                    Some(placement)
                );
                assert_eq!(
                    win.header_height(placement),
                    if placement == Floating && !dynamic {
                        28
                    } else {
                        0
                    },
                    "{app}"
                );
                let origin = desktop
                    .state
                    .toplevel_surface_origin(win.toplevel.wl_surface())
                    .ok_or("unmapped")?;
                assert_eq!(origin.x, win.render_rect.x.round() - 26.);
                assert_eq!(
                    origin.y,
                    win.render_rect.y.round() + f64::from(win.header_height(placement)) - 23.
                );
                for i in 0..8 {
                    if !legacy && i % 2 == 0 {
                        send(&mut desktop.socket, 10, 2, &[])?; // unset_mode
                    } else {
                        send(&mut desktop.socket, 10, 1, &[if dynamic { 1 } else { 2 }])?;
                    }
                    send(&mut desktop.socket, 5, 6, &[])?;
                    desktop.state.sync_layout_and_focus();
                }
                assert_eq!(
                    desktop.configures()?,
                    (vec![], vec![]),
                    "{app} {placement:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn decoration_requests_survive_layout_changes_and_destroy_restores_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        use smithay::{
            reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode,
            wayland::shell::xdg::decoration::XdgDecorationHandler,
        };
        use soopr_core::layout::WindowPlacement;

        let Desktop { mut state, id, .. } = desktop()?;
        let surface = state
            .core
            .windows
            .get(id)
            .ok_or("missing window")?
            .toplevel
            .clone();
        let configured = || surface.with_pending_state(|s| s.decoration_mode);
        let inset = |state: &State| {
            state
                .core
                .windows
                .get(id)
                .map(|w| w.header_height(WindowPlacement::Floating))
        };
        state.request_mode(surface.clone(), Mode::ClientSide);
        assert_eq!(configured(), Some(Mode::ServerSide));
        state.execute_ipc_dispatch(Action::ToggleFloating)?;
        assert_eq!(configured(), Some(Mode::ClientSide));
        assert_eq!(inset(&state), Some(0));
        state.request_mode(surface.clone(), Mode::ServerSide);
        assert_eq!(configured(), Some(Mode::ServerSide));
        assert_eq!(inset(&state), Some(crate::state::HEADER_HEIGHT));
        state.decoration_destroyed(surface.clone());
        assert_eq!(configured(), None);
        assert_eq!(inset(&state), Some(crate::state::HEADER_HEIGHT));
        Ok(())
    }

    fn bind_keyboard(
        socket: &mut UnixStream,
        display: &mut smithay::reexports::wayland_server::Display<State>,
        state: &mut State,
        version: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        send(socket, 1, 1, &[8])?; // new registry
        display.dispatch_clients(state)?;
        display.flush_clients()?;
        loop {
            let (object, _, payload) = event(socket)?;
            if object != 8 {
                continue;
            }
            let mut fields = payload.as_slice();
            let name = word(&mut fields)?;
            let len = word(&mut fields)?;
            if fields.get(..len as usize) == Some(b"wl_seat\0") {
                send(
                    socket,
                    8,
                    0,
                    &[
                        name,
                        len,
                        u32::from_ne_bytes(*b"wl_s"),
                        u32::from_ne_bytes(*b"eat\0"),
                        version,
                        9,
                    ],
                )?;
                break;
            }
        }
        send(socket, 9, 1, &[10])?; // wl_seat.get_keyboard
        display.dispatch_clients(state)?;
        Ok(())
    }

    #[test]
    fn shortcut_repeat_info_precedes_client_press_and_restores()
    -> Result<(), Box<dyn std::error::Error>> {
        use smithay::backend::input::{
            InputTime,
            KeyState::{Pressed, Released},
            Keycode,
        };
        for version in [1, 4, 9] {
            let Desktop {
                mut state,
                mut socket,
                mut display,
                ..
            } = desktop()?;
            bind_keyboard(&mut socket, &mut display, &mut state, version)?;
            let mut key = |code: u32, edge| {
                state.handle_key(Keycode::new(code + 8), edge, InputTime::now(), false)
            };
            // Text, Shift+A, Backspace, Delete, Left. A second down is
            // not a new physical press, even if the backend supplies one.
            for code in [30, 42, 30, 14, 111, 105] {
                key(code, Pressed);
                key(code, Pressed);
                if code != 42 {
                    key(code, Released);
                }
            }
            key(42, Released);
            key(29, Pressed);
            for code in [47, 47, 46] {
                key(code, Pressed);
                key(code, Pressed);
                key(code, Released);
            }
            key(42, Pressed);
            key(47, Pressed);
            key(29, Released);
            key(29, Pressed);
            key(47, Pressed);
            key(47, Released);
            key(29, Released);
            key(42, Released);
            send(&mut socket, 1, 0, &[11])?;
            display.dispatch_clients(&mut state)?;
            display.flush_clients()?;
            let mut rate = None;
            let mut downs = Vec::new();
            let mut rates = Vec::new();
            loop {
                let (object, opcode, payload) = event(&mut socket)?;
                if object == 11 {
                    break;
                }
                if object != 10 {
                    continue;
                }
                let mut fields = payload.as_slice();
                if opcode == 5 {
                    let hz = word(&mut fields)?;
                    assert_eq!(word(&mut fields)?, 220);
                    rate = Some(hz);
                    rates.push(hz);
                } else if opcode == 3 {
                    let _ = (word(&mut fields)?, word(&mut fields)?);
                    let code = word(&mut fields)?;
                    if word(&mut fields)? == 1 {
                        if version >= 4 && !matches!(code, 29 | 42) {
                            assert_eq!(rate, Some(if matches!(code, 46 | 47) { 0 } else { 35 }));
                        }
                        downs.push(code);
                    }
                }
            }
            assert_eq!(
                downs,
                [30, 42, 30, 14, 111, 105, 29, 47, 47, 46, 42, 47, 29]
            );
            if version >= 4 {
                assert_eq!(rates, [35, 0, 35, 0, 35, 0, 35, 0, 35]);
            } else {
                assert!(rates.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn held_binds_survive_focus_and_workspace_changes() -> Result<(), Box<dyn std::error::Error>> {
        use smithay::backend::input::{
            InputTime,
            KeyState::{Pressed, Released},
            Keycode,
        };
        use soopr_core::layout::{ElementInfo, LayoutOp};
        let Desktop {
            mut state,
            mut socket,
            mut display,
            id,
            ..
        } = desktop()?;
        state.core.keymap = soopr_config::parse_and_validate_str(
            include_str!("../../../defaults/soopr.toml"),
            std::path::Path::new("soopr.toml"),
        )?
        .keymap;
        send(&mut socket, 3, 0, &[8])?;
        send(&mut socket, 4, 2, &[9, 8])?;
        send(&mut socket, 9, 1, &[10])?;
        send(&mut socket, 8, 6, &[])?;
        display.dispatch_clients(&mut state)?;
        let second = state
            .core
            .windows
            .keys()
            .find(|&w| w != id)
            .ok_or("second")?;
        state
            .core
            .windows
            .get_mut(second)
            .ok_or("missing")?
            .is_mapped = true;
        state.core.layout.apply(LayoutOp::InsertTiled {
            window: second,
            info: ElementInfo::default(),
            target_ws: None,
        });
        state.sync_layout_and_focus();
        let key = |state: &mut State, code: u32, edge| {
            state.handle_key(Keycode::new(code + 8), edge, InputTime::now(), false)
        };
        key(&mut state, 56, Pressed);
        for target in [id, second] {
            for _ in 0..3 {
                key(&mut state, 15, Pressed);
                assert_eq!(state.core.focused_window, Some(target));
            }
            key(&mut state, 15, Released);
        }
        key(&mut state, 56, Released);
        key(&mut state, 125, Pressed);
        key(&mut state, 16, Pressed);
        state
            .core
            .layout
            .apply(LayoutOp::FocusWindow { window: id });
        state.sync_layout_and_focus();
        key(&mut state, 125, Released);
        key(&mut state, 125, Pressed);
        key(&mut state, 16, Pressed);
        key(&mut state, 16, Released);
        key(&mut state, 16, Pressed);
        key(&mut state, 16, Released);
        let first_ws = state.core.active_workspace_id();
        key(&mut state, 3, Pressed);
        assert_ne!(state.core.active_workspace_id(), first_ws);
        state.execute_ipc_dispatch(Action::Workspace { index: 1 })?;
        key(&mut state, 3, Pressed);
        assert_eq!(state.core.active_workspace_id(), first_ws);
        state.release_all_pressed_keys();
        assert!(state.core.suppressed_keys.is_empty());
        send(&mut socket, 1, 0, &[11])?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        let mut closes = Vec::new();
        loop {
            let (object, opcode, _) = event(&mut socket)?;
            if object == 11 {
                break;
            }
            if matches!(object, 7 | 10) && opcode == 1 {
                closes.push(object);
            }
        }
        assert_eq!(closes, [10, 7]);
        Ok(())
    }

    #[test]
    fn numlock_bypasses_binds_and_advertises_locked_mod2_to_focused_client()
    -> Result<(), Box<dyn std::error::Error>> {
        use smithay::backend::input::{InputTime, KeyState, Keycode};
        let Desktop {
            mut state,
            mut display,
            mut socket,
            ..
        } = desktop()?;
        state.core.keymap = soopr_config::parse_and_validate_str(
            "[[bind]]\nmods=[]\nkey='code:69'\naction='toggle_floating'",
            std::path::Path::new("input.toml"),
        )?
        .keymap;
        bind_keyboard(&mut socket, &mut display, &mut state, 1)?;
        state.initialize_numlock();
        for _ in 0..2 {
            for edge in [KeyState::Pressed, KeyState::Released] {
                state.handle_key(Keycode::new(69 + 8), edge, InputTime::now(), true);
            }
        }
        send(&mut socket, 1, 0, &[11])?; // wl_display.sync
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        let mut keys = Vec::new();
        let mut locks = Vec::new();
        loop {
            let (object, opcode, payload) = event(&mut socket)?;
            if object == 11 {
                break;
            }
            if object != 10 {
                continue;
            }
            let mut fields = payload.as_slice();
            match opcode {
                3 => {
                    // wl_keyboard.key
                    let _ = (word(&mut fields)?, word(&mut fields)?);
                    keys.push((word(&mut fields)?, word(&mut fields)?));
                }
                4 => {
                    // wl_keyboard.modifiers
                    let _ = (word(&mut fields)?, word(&mut fields)?, word(&mut fields)?);
                    locks.push(word(&mut fields)? & 16 != 0);
                }
                _ => {}
            }
        }
        assert_eq!(keys, [(69, 1), (69, 0), (69, 1), (69, 0)]);
        locks.dedup();
        assert!(locks.ends_with(&[true, false, true]), "{locks:?}");
        Ok(())
    }

    #[test]
    fn dock_preview_activates_and_closes_only_the_selected_firefox_toplevel()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::shell::dock;
        use smithay::{
            backend::input::{ButtonState, InputTime},
            input::pointer::MotionEvent,
            utils::SERIAL_COUNTER,
        };
        use soopr_config::schema::{DockConfig, LiquidLevel};
        use soopr_core::{
            geometry::LogicalRect,
            layout::{ElementInfo, LayoutOp},
        };
        let Desktop {
            mut state,
            mut socket,
            mut display,
            id,
            output,
            ..
        } = desktop()?;
        state.core.windows.get_mut(id).ok_or("first")?.app_id = "firefox".into();
        state.execute_ipc_dispatch(Action::Workspace { index: 2 })?;
        let second_ws = state.core.active_workspace_id();
        send(&mut socket, 3, 0, &[8])?;
        send(&mut socket, 4, 2, &[9, 8])?;
        send(&mut socket, 9, 1, &[10])?;
        send(&mut socket, 8, 6, &[])?;
        display.dispatch_clients(&mut state)?;
        let second = state
            .core
            .windows
            .keys()
            .find(|&w| w != id)
            .ok_or("second")?;
        let win = state.core.windows.get_mut(second).ok_or("second")?;
        win.is_mapped = true;
        win.app_id = "firefox".into();
        state.core.layout.apply(LayoutOp::InsertTiled {
            window: second,
            info: ElementInfo::default(),
            target_ws: second_ws,
        });
        state.sync_layout_and_focus();
        state.minimize_window(second)?;
        state.execute_ipc_dispatch(Action::Workspace { index: 1 })?;
        assert_eq!(state.core.focused_window, Some(id));
        let cfg = DockConfig {
            pinned_apps: vec!["firefox".into()],
            search_pill: false,
            ..Default::default()
        };
        let tick = |state: &mut State, ms, pointer| {
            let core = &mut state.core;
            core.dock.output = Some(output);
            core.dock.update_running(
                dock::Scene {
                    area: LogicalRect::new(0., 0., 1000., 720.),
                    cfg: &cfg,
                    mode: soopr_ipc::WorkspaceMode::Floating,
                    level: LiquidLevel::Off,
                    pointer,
                    now: Duration::from_millis(ms),
                    wall: Duration::from_millis(ms),
                    animate: false,
                },
                dock::targets(&core.windows, &core.minimized, core.focused_window),
                std::iter::empty(),
                core.layout.output_working_area(output),
            );
        };
        let click = |state: &mut State, location: (f64, f64)| {
            state.core.pointer.clone().motion(
                state,
                None,
                &MotionEvent {
                    location: location.into(),
                    serial: SERIAL_COUNTER.next_serial(),
                    time: InputTime::now(),
                },
            );
            for edge in [ButtonState::Pressed, ButtonState::Released] {
                state.handle_pointer_button(output, 0x110, edge, InputTime::now());
            }
        };
        for (ms, close) in [(0, false), (500, false), (1000, true)] {
            tick(&mut state, ms, (500., 300.));
            tick(&mut state, ms + 1, (500., 676.));
            tick(&mut state, ms + 221, (500., 676.));
            let popup = state.core.dock.preview.popup.as_ref().ok_or("no preview")?;
            let [first, other] = popup.cards.as_slice() else {
                return Err("expected two Firefox cards".into());
            };
            assert_eq!((first.id, other.id), (id, second));
            let pos = if close {
                other.close().center()
            } else {
                other.image().center()
            };
            tick(&mut state, ms + 230, pos);
            click(&mut state, pos);
            assert!(state.core.dock.preview.popup.is_none());
            assert!(!state.core.minimized.contains_key(&second));
            if !close {
                assert_eq!(state.core.layout.window_workspace(&second), second_ws);
                assert_eq!(state.core.active_workspace_id(), second_ws);
                assert_eq!(state.core.focused_window, Some(second));
                state.execute_ipc_dispatch(Action::Workspace { index: 1 })?;
            } else {
                assert_eq!(state.core.focused_window, Some(id));
            }
        }
        // A wl_display.sync barrier also catches a close sent to the sibling.
        send(&mut socket, 1, 0, &[11])?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        let mut closed = Vec::new();
        loop {
            match event(&mut socket)? {
                (11, 0, _) => break,
                (object @ (7 | 10), 1, _) => closed.push(object),
                _ => {}
            }
        }
        assert_eq!(closed, [10]);
        Ok(())
    }

    #[test]
    fn files_pointer_clicks_keep_focus_and_restore_exact_geometry()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::state::{HeaderAction, header_buttons};
        use smithay::{
            backend::input::{ButtonState, InputTime},
            input::pointer::MotionEvent,
            utils::SERIAL_COUNTER,
        };
        use soopr_core::{
            geometry::{LogicalRect, OutputScale},
            layout::{LayoutOp, WindowPlacement},
        };
        for scale in [1., 1.2, 1.25, 1.5] {
            let Desktop {
                mut state,
                mut display,
                mut socket,
                id,
                output,
                ..
            } = desktop()?;
            // Late xdg_toplevel.set_app_id after the initial configure.
            send(
                &mut socket,
                7,
                3,
                &[
                    12,
                    u32::from_ne_bytes(*b"soop"),
                    u32::from_ne_bytes(*b"r-fi"),
                    u32::from_ne_bytes(*b"les\0"),
                ],
            )?;
            display.dispatch_clients(&mut state)?;
            let win = state.core.windows.get_mut(id).ok_or("window")?;
            assert_eq!(win.app_id, "soopr-files");
            win.decoration = crate::shell::decorations::Decoration::ClientFrame;
            assert_eq!(win.header_height(WindowPlacement::Tiled), 0);
            assert_eq!(win.header_height(WindowPlacement::Floating), 28);
            state.core.layout.apply(LayoutOp::UpdateOutput {
                id: output,
                logical_rect: LogicalRect::new(0., 0., 1000., 720.),
                scale: OutputScale::new(scale),
            });
            state
                .core
                .layout
                .apply(LayoutOp::UpdateOutputExclusiveZone {
                    id: output,
                    non_exclusive_rect: Some(LogicalRect::new(0., 48., 1000., 672.)),
                });
            state.execute_ipc_dispatch(Action::ToggleFloating)?;
            let before = state.core.windows.get(id).ok_or("float")?.render_rect;
            let click = |state: &mut State, action, ms| -> Result<(), String> {
                let rect = state.core.windows.get(id).ok_or("frame")?.render_rect;
                let x = header_buttons(rect.width)
                    .into_iter()
                    .find(|(a, _)| *a == action)
                    .map_or(80., |(_, x)| x);
                let quantize = |v: f64| (v * scale).round() / scale;
                state.core.pointer.clone().motion(
                    state,
                    None,
                    &MotionEvent {
                        location: (quantize(rect.x + x), quantize(rect.y + 14.)).into(),
                        serial: SERIAL_COUNTER.next_serial(),
                        time: InputTime::from_millis(ms),
                    },
                );
                for edge in [ButtonState::Pressed, ButtonState::Released] {
                    state.handle_pointer_button(output, 0x110, edge, InputTime::from_millis(ms));
                }
                assert!(!state.core.pointer.is_grabbed());
                Ok(())
            };
            for (ms, maximized) in [(100, false), (250, true), (750, true), (950, false)] {
                click(&mut state, HeaderAction::Drag, ms)?;
                let win = state.core.windows.get(id).ok_or("frame")?;
                assert_eq!(win.is_maximized, maximized);
                assert_eq!(state.core.focused_window, Some(id));
                assert!(win.render_rect.y >= 48.);
                if !maximized {
                    assert_eq!(win.render_rect, before);
                }
            }
            click(&mut state, HeaderAction::ToggleMaximize, 1500)?;
            assert!(
                state
                    .core
                    .windows
                    .get(id)
                    .is_some_and(|win| win.is_maximized)
            );
            click(&mut state, HeaderAction::ToggleMaximize, 1600)?;
            assert_eq!(
                state.core.windows.get(id).ok_or("restored")?.render_rect,
                before
            );
            use crate::shell::dock::{App, Hit, Target};
            click(&mut state, HeaderAction::Minimize, 1800)?;
            assert!(state.core.minimized.contains_key(&id));
            state.dock_click(
                output,
                0x110,
                Hit::App(App {
                    name: "soopr-files".into(),
                    pinned: true,
                    window: Some(Target {
                        id,
                        minimized: true,
                        focused: false,
                        sticky: false,
                        top: false,
                    }),
                }),
            );
            assert!(!state.core.minimized.contains_key(&id));
            assert_eq!(state.core.focused_window, Some(id));
            assert_eq!(
                state.core.layout.window_placement(&id),
                Some(WindowPlacement::Floating)
            );
            assert_eq!(
                state
                    .core
                    .windows
                    .get(id)
                    .ok_or("dock restore")?
                    .render_rect,
                before
            );
            click(&mut state, HeaderAction::Close, 2000)?;
            display.flush_clients()?;
            while !matches!(event(&mut socket)?, (7, 1, _)) {}
        }
        Ok(())
    }

    #[test]
    fn search_panel_hit_testing_uses_the_configured_rectangle_without_an_inset()
    -> Result<(), Box<dyn std::error::Error>> {
        use soopr_core::layout::WindowPlacement;
        let Desktop {
            mut state,
            id,
            output,
            ..
        } = desktop()?;
        state.execute_ipc_dispatch(Action::ToggleFloating)?;
        let win = state
            .core
            .windows
            .get_mut(id)
            .ok_or("missing search panel")?;
        win.app_id = "soopr-spotlight".into();
        win.tier = soopr_config::schema::WindowTier::Popup;
        assert_eq!(win.header_height(WindowPlacement::Floating), 0);
        state.sync_layout_and_focus();
        let rect = state
            .core
            .windows
            .get(id)
            .ok_or("missing panel")?
            .render_rect;
        let mut visible = state.core.layout.visible_windows_for_output(output);
        let tiers =
            crate::workspace::prepare_scene(&state.core.layout, &state.core.windows, &mut visible);
        assert_eq!(tiers.popups.first().map(|p| p.render_rect), Some(rect));
        Ok(())
    }

    #[test]
    fn pickers_stay_local_and_all_close_actions_deliver_xdg_close()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::shell::dock::{Action as DockAction, App, Target};
        for (app, action) in ["soopr-wallpaper-picker", "soopr-files-picker"]
            .into_iter()
            .flat_map(|app| ["keyboard", "header", "dock"].map(|action| (app, action)))
        {
            let Desktop {
                mut state,
                id,
                mut display,
                mut socket,
                ..
            } = desktop()?;
            state
                .core
                .windows
                .get_mut(id)
                .ok_or("missing picker")?
                .app_id = app.into();
            state.sync_layout_and_focus();
            let origin = state.core.layout.window_workspace(&id);
            assert_eq!(
                state.core.layout.window_placement(&id),
                Some(soopr_core::layout::WindowPlacement::Floating)
            );
            assert!(state.toggle_window_flag_for(id, true).is_err());
            state.execute_ipc_dispatch(Action::Workspace { index: 2 })?;
            assert_eq!(state.core.layout.window_workspace(&id), origin);
            assert_ne!(state.core.focused_window, Some(id));
            state.execute_ipc_dispatch(Action::Workspace { index: 1 })?;
            match action {
                "keyboard" => state.execute_bind_action(soopr_config::BindAction::CloseActive),
                "header" => state.activate_header_button(id, crate::state::HeaderAction::Close),
                _ => {
                    state.minimize_window(id)?;
                    state.dock_action(
                        &App {
                            name: app.into(),
                            pinned: false,
                            window: Some(Target {
                                id,
                                minimized: true,
                                focused: false,
                                sticky: false,
                                top: false,
                            }),
                        },
                        DockAction::Close,
                    )?;
                }
            }
            display.flush_clients()?;
            while !matches!(event(&mut socket)?, (7, 1, _)) {}
            assert!(!state.core.windows.contains_key(id));
            assert!(!state.core.minimized.contains_key(&id));
            assert!(state.core.layout.window_workspace(&id).is_none());
        }
        Ok(())
    }

    #[test]
    fn monitor_attaches_at_rail_start_and_dismisses_on_switch()
    -> Result<(), Box<dyn std::error::Error>> {
        use soopr_config::schema::{WindowAnchor, WindowTier};
        use soopr_core::{geometry::LogicalRect, layout::LayoutOp};
        for app in ["soopr-monitor", "soopr-sysmon"] {
            let Desktop {
                mut state,
                id,
                output,
                mut display,
                mut socket,
                ..
            } = desktop()?;
            std::sync::Arc::make_mut(&mut state.core.config)
                .appearance
                .bar_position = soopr_config::BarPosition::Left;
            state
                .core
                .layout
                .apply(LayoutOp::UpdateOutputExclusiveZone {
                    id: output,
                    non_exclusive_rect: Some(LogicalRect::new(44., 36., 956., 648.)),
                });
            let win = state.core.windows.get_mut(id).ok_or("monitor")?;
            win.app_id = app.into();
            win.tier = WindowTier::Popup;
            win.top_anchor = Some((WindowAnchor::TopLeft, 900.));
            win.trigger_y = 700.;
            state.sync_layout_and_focus();
            let win = state.core.windows.get(id).ok_or("monitor")?;
            let rect = win.render_rect;
            assert_eq!((rect.x, rect.y), (44., 36.));
            let bar = LogicalRect::new(8., 10., 36., 700.);
            for motion in [
                crate::state::BarMotion::Open,
                crate::state::BarMotion::Retract,
            ] {
                let start = win.entrance(motion, bar, rect).ok_or("missing motion")?;
                assert_eq!((start.x, start.y), (44., 36.));
            }
            let origin = state.core.layout.window_workspace(&id);
            state.execute_ipc_dispatch(Action::Workspace { index: 2 })?;
            assert_eq!(state.core.layout.window_workspace(&id), origin);
            display.flush_clients()?;
            while !matches!(event(&mut socket)?, (7, 1, _)) {}
        }
        Ok(())
    }

    #[test]
    fn fullscreen_reverses_from_sample_and_disable_settles()
    -> Result<(), Box<dyn std::error::Error>> {
        let Desktop { mut state, id, .. } = desktop()?;
        let set = |state: &mut State, key: &str, value: &str| {
            state.execute_ipc_request(Request::SetConfig {
                dotted_key: format!("animations.{key}"),
                toml_value: value.into(),
                persist: false,
            })
        };
        state.core.ephemeral_config_toml = Some("[performance]\nprofile='balanced'\n".into());
        set(&mut state, "duration_scale", "8.0")?;
        let ms = std::time::Duration::from_millis;
        state.core.clock.advance_mock(ms(2000));
        let rect = |state: &State| {
            state
                .core
                .anim_tracks
                .get(id)
                .map(|t| t.rect)
                .ok_or("track")
        };
        let origin = rect(&state)?.target();
        state.execute_bind_action(soopr_config::BindAction::ToggleFullscreen);
        let full = rect(&state)?;
        assert_ne!(origin, full.target());
        assert_eq!(full.value_at(state.core.clock.animation_now()), origin);
        state.core.clock.advance_mock(ms(400));
        let mid = full.value_at(state.core.clock.animation_now());
        assert_ne!(mid, full.target());
        set(&mut state, "duration_scale", "0.25")?;
        state.execute_bind_action(soopr_config::BindAction::ToggleFullscreen);
        assert_eq!(
            rect(&state)?.value_at(state.core.clock.animation_now()),
            mid
        );
        assert_eq!(rect(&state)?.target(), origin);
        set(&mut state, "enabled", "false")?;
        assert!(rect(&state)?.is_complete());
        Ok(())
    }

    #[test]
    fn settings_maximizes_and_restores_in_both_workspace_modes()
    -> Result<(), Box<dyn std::error::Error>> {
        use soopr_core::layout::WindowPlacement;
        use soopr_ipc::WorkspaceMode;
        let Desktop { mut state, id, .. } = desktop()?;
        state.core.windows.get_mut(id).ok_or("settings")?.app_id = "soopr-settings".into();
        let ws = state.core.layout.window_workspace(&id).ok_or("workspace")?;
        for (mode, placement) in [
            (WorkspaceMode::Tiling, WindowPlacement::Tiled),
            (WorkspaceMode::Floating, WindowPlacement::Floating),
        ] {
            state.set_workspace_mode(ws, Some(mode));
            assert_eq!(state.core.layout.window_placement(&id), Some(placement));
            assert!(state.set_floating_maximized(id, true));
            assert!(state.core.windows.get(id).is_some_and(|w| w.is_maximized));
            assert!(state.set_floating_maximized(id, false));
            assert_eq!(state.core.layout.window_placement(&id), Some(placement));
            state.execute_bind_action(soopr_config::BindAction::ToggleFullscreen);
            assert!(matches!(
                state.core.layout.window_placement(&id),
                Some(WindowPlacement::Fullscreen { .. })
            ));
            state.execute_bind_action(soopr_config::BindAction::ToggleFullscreen);
            assert_eq!(state.core.layout.window_placement(&id), Some(placement));
        }
        Ok(())
    }

    #[test]
    fn workspace_apps_stay_on_their_workspace_until_explicitly_pinned()
    -> Result<(), Box<dyn std::error::Error>> {
        use soopr_config::schema::WindowTier;
        for app in ["soopr-settings", "soopy", "soopr-files", "org.soopr.files"] {
            let Desktop {
                mut state,
                id,
                output,
                ..
            } = desktop()?;
            let win = state.core.windows.get_mut(id).ok_or("missing app")?;
            win.app_id = app.into();
            // Even a pre-3.4A popup rule must not implicitly pin this app.
            win.tier = WindowTier::Popup;
            state.sync_layout_and_focus();
            let origin = state.core.layout.window_workspace(&id);
            state.execute_ipc_dispatch(Action::Workspace { index: 2 })?;
            assert_eq!(state.core.layout.window_workspace(&id), origin);
            assert!(
                state
                    .core
                    .layout
                    .visible_windows_for_output(output)
                    .is_empty()
            );
            state.execute_ipc_dispatch(Action::Workspace { index: 1 })?;
            state.execute_ipc_dispatch(Action::ToggleSticky)?;
            state.execute_ipc_dispatch(Action::Workspace { index: 2 })?;
            let info = state
                .build_single_ipc_window(id)
                .ok_or("missing pinned app")?;
            assert!(info.sticky);
            assert_eq!(info.workspace.as_deref(), Some("2"));
        }
        Ok(())
    }

    #[test]
    fn sticky_stays_on_output_and_top_flag_beats_raise_order()
    -> Result<(), Box<dyn std::error::Error>> {
        use soopr_core::layout::{ElementInfo, LayoutOp};
        let Desktop {
            _events,
            mut display,
            mut state,
            mut socket,
            id,
            output,
        } = desktop()?;
        state.execute_ipc_dispatch(Action::ToggleSticky)?;
        state.execute_ipc_dispatch(Action::ToggleAlwaysOnTop)?;
        state.execute_ipc_dispatch(Action::Workspace { index: 2 })?;
        let info = state
            .build_single_ipc_window(id)
            .ok_or("no sticky window")?;
        assert_eq!(info.workspace.as_deref(), Some("2"));
        assert!(info.sticky && info.always_on_top && info.focused);
        // Add and raise a normal floating client above the original tiled one.
        send(&mut socket, 3, 0, &[8])?;
        send(&mut socket, 4, 2, &[9, 8])?;
        send(&mut socket, 9, 1, &[10])?;
        send(&mut socket, 8, 6, &[])?;
        display.dispatch_clients(&mut state)?;
        let (second, win) = state
            .core
            .windows
            .iter_mut()
            .find(|(w, _)| *w != id)
            .ok_or("second window")?;
        win.is_mapped = true;
        state.core.layout.apply(LayoutOp::InsertTiled {
            window: second,
            info: ElementInfo::default(),
            target_ws: None,
        });
        state.sync_layout_and_focus();
        state.toggle_window_floating(second);
        let mut visible = state.core.layout.visible_windows_for_output(output);
        assert_eq!(visible.first().map(|w| w.window), Some(second));
        let scene =
            crate::workspace::prepare_scene(&state.core.layout, &state.core.windows, &mut visible);
        assert_eq!(scene.workspace.first().map(|w| w.window), Some(id));
        state.minimize_window(id)?;
        let info = state
            .build_single_ipc_window(id)
            .ok_or("missing minimized window")?;
        assert!(info.minimized && info.sticky && !info.focused);
        state.execute_ipc_dispatch(Action::Workspace { index: 3 })?;
        assert!(
            state
                .core
                .layout
                .visible_windows_for_output(output)
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn snap_drag_release_restore_and_resize_burst() -> Result<(), Box<dyn std::error::Error>> {
        use smithay::{
            backend::input::{ButtonState, InputTime},
            input::pointer::{ButtonEvent, GrabStartData, MotionEvent},
            utils::SERIAL_COUNTER,
        };
        use soopr_core::{
            geometry::{LogicalRect, ResizeEdge},
            layout::LayoutOp,
        };
        use soopr_ipc::SnapTarget;
        let Desktop {
            _events,
            mut state,
            id,
            output,
            mut display,
            socket: _socket,
        } = desktop()?;
        let tiled = state.core.windows.get(id).ok_or("no tile")?.render_rect;
        assert!(
            state
                .execute_ipc_dispatch(Action::Snap(SnapTarget::Left))
                .is_err()
        );
        assert!(state.core.preview_at(id, (0., 50.)).is_none());
        assert_eq!(
            state
                .core
                .windows
                .get(id)
                .ok_or("tile disappeared")?
                .render_rect,
            tiled
        );
        state
            .core
            .layout
            .apply(LayoutOp::UpdateOutputExclusiveZone {
                id: output,
                non_exclusive_rect: Some(LogicalRect::new(0., 32., 1000., 688.)),
            });
        state.toggle_window_floating(id);
        let rect = |s: &State| {
            s.core
                .windows
                .get(id)
                .map(|w| w.render_rect)
                .ok_or("missing window")
        };
        let before = rect(&state)?;
        let pointer = state.core.pointer.clone();
        let press = |s: &mut State, location| {
            let serial = SERIAL_COUNTER.next_serial();
            pointer.motion(
                s,
                None,
                &MotionEvent {
                    location,
                    serial,
                    time: InputTime::now(),
                },
            );
            pointer.button(
                s,
                &ButtonEvent {
                    button: 0x110,
                    state: ButtonState::Pressed,
                    serial,
                    time: InputTime::now(),
                },
            );
            (
                serial,
                GrabStartData {
                    focus: None,
                    button: 0x110,
                    location,
                },
            )
        };
        let release = |s: &mut State| {
            pointer.button(
                s,
                &ButtonEvent {
                    button: 0x110,
                    state: ButtonState::Released,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: InputTime::now(),
                },
            )
        };
        let motion = |s: &mut State, location| {
            pointer.motion(
                s,
                None,
                &MotionEvent {
                    location,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: InputTime::now(),
                },
            )
        };
        let (serial, start) = press(&mut state, before.center().into());
        state.start_pointer_move_grab(id, start, serial);
        motion(&mut state, (1., 1.).into());
        let preview = state.core.snap_preview.ok_or("no preview")?;
        assert_eq!(preview.target, SnapTarget::TopLeft);
        assert!(preview.rect.y >= 32.);
        release(&mut state);
        assert_eq!(rect(&state)?, preview.rect);
        assert!(state.core.snap_preview.is_none());
        state.execute_ipc_dispatch(Action::Snap(SnapTarget::Right))?;
        state.execute_ipc_dispatch(Action::Snap(SnapTarget::Restore))?;
        assert_eq!(rect(&state)?, before);
        let (serial, start) = press(&mut state, before.center().into());
        state.start_pointer_resize_grab(id, start, Some(ResizeEdge::BottomRight), serial);
        for d in 1..=12 {
            motion(
                &mut state,
                (before.center().0 + f64::from(d), before.center().1).into(),
            );
        }
        assert!(state.core.pending_resize.is_some());
        assert_eq!(rect(&state)?, before);
        release(&mut state);
        assert_eq!(rect(&state)?.width, before.width + 12.);
        assert!(state.core.pending_resize.is_none());
        display.flush_clients()?;
        Ok(())
    }

    /// Check layout configures and Smithay's set_minimized callback over a Wayland socket.
    #[test]
    fn xdg_and_ipc_share_minimized_lifecycle() -> Result<(), Box<dyn std::error::Error>> {
        use slotmap::Key;
        let Desktop {
            _events,
            mut display,
            mut state,
            mut socket,
            id,
            output,
        } = desktop()?;
        let raw = id.data().as_ffi();
        // Exercise the actual layout sync with a mapped xdg_toplevel.
        let active = state.core.resolve_workspace_id(None)?;
        let cascade = state.core.cascade_rect(active, 0).ok_or("missing area")?;
        state.execute_ipc_request(Request::Dispatch(Action::ToggleWorkspaceMode))?;
        let floating = state
            .core
            .windows
            .get(id)
            .ok_or("missing floating window")?;
        assert_eq!(floating.mode, crate::state::WindowMode::Floating);
        assert!((floating.render_rect.width - cascade.width).abs() <= 1.);
        let floating_size = (
            floating.render_rect.width.round() as i32,
            floating.render_rect.height.round() as i32 - crate::state::HEADER_HEIGHT,
        );
        state.execute_ipc_request(Request::Dispatch(Action::ToggleWorkspaceMode))?;
        let tiled = state.core.windows.get(id).ok_or("missing tiled window")?;
        assert_eq!(tiled.mode, crate::state::WindowMode::Tiled);
        assert!(tiled.saved_floating_rect.is_some());
        assert!(tiled.render_rect.width > cascade.width);
        let tiled_size = (
            tiled.render_rect.width.round() as i32,
            tiled.render_rect.height.round() as i32,
        );
        // wl_display.sync bounds the configure events for these two transitions.
        send(&mut socket, 1, 0, &[8])?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
        let mut sizes = Vec::new();
        loop {
            let (object, opcode, data) = event(&mut socket)?;
            if object == 8 {
                break;
            }
            if object == 7 && opcode == 0 {
                let mut data = data.as_slice();
                sizes.push((word(&mut data)? as i32, word(&mut data)? as i32));
            }
        }
        assert!(sizes.ends_with(&[floating_size, tiled_size]), "{sizes:?}");
        send(&mut socket, 7, 13, &[])?; // xdg_toplevel.set_minimized
        display.dispatch_clients(&mut state)?;
        let Response::Minimized(items) = state.execute_ipc_request(Request::Minimized)? else {
            return Err("invalid minimized response".into());
        };
        assert_eq!(
            serde_json::to_value(items)?,
            serde_json::json!([
                {"id": raw, "app_id": "kitty", "title": "Shell", "tier": "workspace"}
            ])
        );
        assert!(state.core.ipc.pending.minimized_dirty);
        assert_eq!(state.core.focused_window, None);
        state.execute_ipc_dispatch(Action::Workspace { index: 2 })?;
        let dest = state.core.resolve_workspace_id(None)?;
        state.execute_ipc_dispatch(Action::RestoreMinimized { id: None })?;
        assert_eq!(state.core.layout.window_workspace(&id), Some(dest));
        assert_eq!(state.core.focused_window, Some(id));
        assert!(
            state
                .execute_ipc_dispatch(Action::CloseMinimized { id: raw })
                .is_err()
        );
        state.execute_ipc_dispatch(Action::MinimizeFocused)?;
        state.execute_ipc_dispatch(Action::RestoreMinimized { id: Some(raw) })?;
        use crate::state::HeaderAction;
        use soopr_core::layout::WindowPlacement;
        state.execute_ipc_dispatch(Action::ToggleFloating)?;
        assert_eq!(
            state.core.layout.window_placement(&id),
            Some(WindowPlacement::Floating)
        );
        for workspace_float in [false, true] {
            let before = state
                .core
                .windows
                .get(id)
                .ok_or("missing float")?
                .render_rect;
            state.activate_header_button(id, HeaderAction::ToggleMaximize);
            let win = state
                .core
                .windows
                .get(id)
                .ok_or("missing maximized window")?;
            assert!(win.is_maximized && win.saved_floating_rect.is_some());
            assert_eq!(win.mode, crate::state::WindowMode::Floating);
            assert_eq!(win.header_height(WindowPlacement::Floating), 28);
            assert_eq!(
                state.core.layout.window_placement(&id),
                Some(WindowPlacement::Floating)
            );
            let area = state
                .core
                .layout
                .output_working_area(state.core.layout.focused_output.ok_or("missing output")?)
                .ok_or("missing work area")?;
            assert!(area.x >= state.core.config.general.gaps_out, "{area:?}");
            assert_eq!(win.render_rect, area);
            // Verify the actual xdg_toplevel.configure array, including the SSD inset.
            send(&mut socket, 1, 0, &[9])?;
            display.dispatch_clients(&mut state)?;
            display.flush_clients()?;
            let mut maximized = false;
            loop {
                let (object, opcode, data) = event(&mut socket)?;
                if object == 9 {
                    break;
                }
                if object == 7 && opcode == 0 {
                    let mut data = data.as_slice();
                    let size = (word(&mut data)?, word(&mut data)?);
                    let len = word(&mut data)? / 4;
                    maximized = false;
                    for _ in 0..len {
                        maximized |= word(&mut data)? == 1; // xdg_toplevel.state.maximized
                    }
                    if maximized {
                        assert_eq!(size, (area.width as u32, area.height as u32 - 28));
                    }
                }
            }
            assert!(maximized);
            state.activate_header_button(id, HeaderAction::ToggleMaximize);
            let restored = state
                .core
                .windows
                .get(id)
                .ok_or("missing restored window")?;
            assert!(!restored.is_maximized);
            assert_eq!(restored.render_rect, before);
            assert_eq!(state.core.focused_window, Some(id));
            if workspace_float {
                state.activate_header_button(id, HeaderAction::ToggleMaximize);
                state.execute_ipc_dispatch(Action::ToggleWorkspaceMode)?;
                let tiled = state.core.windows.get(id).ok_or("missing tiled window")?;
                assert_eq!(tiled.mode, crate::state::WindowMode::Tiled);
                assert!(!tiled.is_maximized);
            }
            state.execute_ipc_dispatch(Action::ToggleWorkspaceMode)?;
            assert_eq!(
                state
                    .core
                    .windows
                    .get(id)
                    .ok_or("missing float")?
                    .render_rect,
                before
            );
        }
        // A click without motion must not restore. A drag keeps the pointer on the header.
        use smithay::backend::input::ButtonState;
        use smithay::input::pointer::{ButtonEvent, MotionEvent};
        use smithay::utils::SERIAL_COUNTER;
        let before = state
            .core
            .windows
            .get(id)
            .ok_or("missing float")?
            .render_rect;
        state.activate_header_button(id, HeaderAction::ToggleMaximize);
        let pointer = state.core.pointer.clone();
        let serial = SERIAL_COUNTER.next_serial();
        let location = (500., 24.).into();
        pointer.motion(
            &mut state,
            None,
            &MotionEvent {
                location,
                serial,
                time: smithay::backend::input::InputTime::now(),
            },
        );
        pointer.button(
            &mut state,
            &ButtonEvent {
                button: 0x110,
                state: ButtonState::Pressed,
                serial,
                time: smithay::backend::input::InputTime::now(),
            },
        );
        state.core.header_button = Some(crate::state::HeaderPress::PendingDrag(id, serial));
        state.resume_header_drag((501., 25.).into());
        assert!(
            state
                .core
                .windows
                .get(id)
                .is_some_and(|win| win.is_maximized)
        );
        state.resume_header_drag((510., 50.).into());
        let dragged = state.core.windows.get(id).ok_or("missing dragged float")?;
        assert!(!dragged.is_maximized);
        // Moving a fractional rectangle can change the difference of snapped edges by one pixel.
        assert!((dragged.render_rect.width - before.width).abs() <= 1.);
        assert!((dragged.render_rect.height - before.height).abs() <= 1.);
        pointer.button(
            &mut state,
            &ButtonEvent {
                button: 0x110,
                state: ButtonState::Released,
                serial: SERIAL_COUNTER.next_serial(),
                time: smithay::backend::input::InputTime::now(),
            },
        );
        // Even when the layout clamps to gap + border, hit testing and painting must use
        // the popup-specific 8px offset and the cursor captured at map.
        let dock = state.core.windows.get_mut(id).ok_or("missing dock")?;
        dock.tier = soopr_config::schema::WindowTier::Popup;
        dock.top_anchor = Some((soopr_config::schema::WindowAnchor::TopCursor, 500.));
        state.sync_layout_and_focus();
        let mut visible = state.core.layout.visible_windows_for_output(output);
        let tiers =
            crate::workspace::prepare_scene(&state.core.layout, &state.core.windows, &mut visible);
        let popup = tiers
            .popups
            .first()
            .ok_or("missing anchored popup")?
            .render_rect;
        assert_eq!(popup.y, 8.);
        assert_eq!(popup.x + popup.width / 2., 500.);
        // The same floating entry must cover the full output for shell overlays.
        let shell = state.core.windows.get_mut(id).ok_or("missing shell")?;
        shell.app_id = "soopr-launcher".into();
        shell.top_anchor = None;
        state.sync_layout_and_focus();
        let mut visible = state.core.layout.visible_windows_for_output(output);
        let scene =
            crate::workspace::prepare_scene(&state.core.layout, &state.core.windows, &mut visible);
        assert_eq!(
            scene
                .overlays
                .first()
                .ok_or("missing launcher")?
                .render_rect,
            state
                .core
                .layout
                .monitors
                .get(&output)
                .ok_or("missing output")?
                .logical_rect
        );
        assert!(scene.popups.is_empty());
        let shell = state.core.windows.get_mut(id).ok_or("missing shell")?;
        shell.is_modal_dialog = true;
        assert!(!shell.is_overlay(), "a GTK file chooser is not a launcher");
        shell.is_modal_dialog = false;
        shell.is_mapped = false;
        let scene =
            crate::workspace::prepare_scene(&state.core.layout, &state.core.windows, &mut visible);
        assert!(scene.overlays.is_empty());
        let shell = state.core.windows.get_mut(id).ok_or("missing shell")?;
        shell.is_mapped = true;
        shell.app_id = "kitty".into();
        state.activate_header_button(id, HeaderAction::Close);
        state.activate_header_button(id, HeaderAction::Minimize);
        state.execute_ipc_dispatch(Action::CloseMinimized { id: raw })?;
        display.flush_clients()?;
        let mut close_events = 0;
        while close_events < 2 {
            let (object, opcode, _) = event(&mut socket)?;
            if object == 7 && opcode == 1 {
                close_events += 1;
            }
        }
        assert!(state.core.minimized.contains_key(&id));
        send(&mut socket, 7, 0, &[])?; // xdg_toplevel.destroy
        display.dispatch_clients(&mut state)?;
        assert!(state.core.minimized.is_empty());
        assert!(
            state
                .execute_ipc_dispatch(Action::RestoreMinimized { id: Some(raw) })
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn workspace_modes_follow_live_config_until_overridden() -> Result<(), String> {
        use slotmap::SlotMap;
        use soopr_core::{
            geometry::{LogicalRect, OutputScale},
            id::OutputId,
            layout::LayoutOp,
        };
        use soopr_ipc::{
            Action,
            WorkspaceMode::{Floating, Tiling},
        };
        let (_events, _display, mut state) = State::new_headless_for_test()?;
        let output = SlotMap::<OutputId, ()>::with_key().insert(());
        state.core.layout.apply(LayoutOp::AddOutput {
            id: output,
            logical_rect: LogicalRect::new(0., 0., 1200., 900.),
            scale: OutputScale::new(1.),
        });
        let first = state.core.resolve_workspace_id(None)?;
        assert_eq!(state.core.workspace_override(first), None);
        assert_eq!(state.core.workspace_mode(first), Floating);
        state.execute_ipc_request(Request::SetConfig {
            dotted_key: "workspace.default_mode".into(),
            toml_value: "tiling".into(),
            persist: false,
        })?;
        assert_eq!(state.core.workspace_mode(first), Tiling);
        state.execute_ipc_request(Request::Dispatch(Action::ToggleWorkspaceMode))?;
        assert_eq!(state.core.workspace_override(first), Some(Floating));
        state.execute_ipc_dispatch(Action::ToggleWorkspaceMode)?;
        assert_eq!(state.core.workspace_override(first), Some(Tiling));
        state.execute_ipc_request(Request::SetConfig {
            dotted_key: "workspace.default_mode".into(),
            toml_value: "floating".into(),
            persist: false,
        })?;
        assert_eq!(state.core.workspace_mode(first), Tiling);
        state.execute_ipc_dispatch(Action::Workspace { index: 2 })?;
        let second = state.core.resolve_workspace_id(None)?;
        assert_ne!(first, second);
        assert_eq!(state.core.workspace_override(second), None);
        assert_eq!(state.core.workspace_mode(second), Floating);
        for expected in [Tiling, Floating] {
            state.execute_ipc_request(Request::Dispatch(Action::ToggleWorkspaceMode))?;
            assert_eq!(state.core.workspace_mode(second), expected);
            assert_eq!(state.core.workspace_override(second), Some(expected));
            assert!(state.core.workspace_modes.refresh_pending);
            state.flush_coalesced_ipc_events();
        }
        let Response::WorkspaceModes(snapshot) =
            state.execute_ipc_request(Request::WorkspaceModes)?
        else {
            return Err("expected workspace-modes".into());
        };
        assert_eq!(snapshot.default_mode, Floating);
        let current = snapshot
            .workspaces
            .iter()
            .find(|w| w.active)
            .ok_or("missing active workspace")?;
        assert_eq!((current.workspace_windows, current.popup_windows), (0, 0));
        assert_eq!(current.name, "2");
        state.execute_ipc_dispatch(Action::SetWorkspaceMode {
            id: Some(current.id),
            mode: Some(Tiling),
        })?;
        assert_eq!(state.core.workspace_mode(second), Tiling);
        state.execute_ipc_dispatch(Action::SetWorkspaceMode {
            id: None,
            mode: None,
        })?;
        assert_eq!(state.core.workspace_mode(second), Floating);
        state.execute_ipc_request(Request::SetConfig {
            dotted_key: "workspace.default_mode".into(),
            toml_value: "'tiling'".into(),
            persist: false,
        })?;
        assert_eq!(state.core.workspace_mode(second), Tiling);
        assert!(
            state
                .execute_ipc_dispatch(Action::SetWorkspaceMode {
                    id: Some(99),
                    mode: None
                })
                .is_err()
        );
        assert!(state.core.workspace_modes.refresh_pending);
        state.flush_coalesced_ipc_events();
        assert_eq!(state.core.workspace_modes.last_active, Some(second));
        assert!(!state.core.workspace_modes.refresh_pending);
        Ok(())
    }

    #[test]
    fn stalled_sigstop_client_is_dropped_at_256_messages_without_affecting_healthy_subscriber()
    -> Result<(), String> {
        let event_loop: EventLoop<'static, State> =
            EventLoop::try_new().map_err(|e| e.to_string())?;
        let loop_handle = event_loop.handle();
        let sock_path = temp_sock_path("sigstop");

        let mut server = IpcServerState::bind_and_register(sock_path.clone(), &loop_handle)?;

        // Pair 1: Stalled client (never reads a single byte, identical to `SIGSTOP`!).
        let (stalled_srv, _stalled_peer) = UnixStream::pair().map_err(|e| e.to_string())?;
        stalled_srv
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;
        let _ = rustix::net::sockopt::set_socket_send_buffer_size(&stalled_srv, 4_096);
        let stalled_id = server.clients.insert(IpcClient {
            stream: stalled_srv,
            read_buf: Vec::new(),
            out_queue: std::collections::VecDeque::new(),
            front_written_offset: 0,
            queued_bytes: 0,
            is_event_stream: true,
            want_write: std::rc::Rc::new(std::cell::Cell::new(false)),
            token: None,
        });

        // Pair 2: Healthy active subscriber continuously draining NDJSON events.
        let (healthy_srv, healthy_peer) = UnixStream::pair().map_err(|e| e.to_string())?;
        healthy_srv
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;
        healthy_peer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        let healthy_id = server.clients.insert(IpcClient {
            stream: healthy_srv,
            read_buf: Vec::new(),
            out_queue: std::collections::VecDeque::new(),
            front_written_offset: 0,
            queued_bytes: 0,
            is_event_stream: true,
            want_write: std::rc::Rc::new(std::cell::Cell::new(false)),
            token: None,
        });

        let mut healthy_reader = BufReader::new(healthy_peer);
        let mut received_healthy_lines = 0_usize;
        let mut line = String::new();

        // Pump 320 focus-change events (> 256 message quota + small kernel buffer).
        for idx in 1..=320_u64 {
            let evt = Event::WindowFocusChanged { id: Some(idx) };
            server.broadcast_event(&evt, &loop_handle);

            line.clear();
            let n = healthy_reader
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            assert!(n > 0);
            let decoded: Event = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            assert_eq!(decoded, evt);
            received_healthy_lines += 1;
        }

        // Stalled client MUST have been automatically evicted when its queue exceeded `MAX_QUEUED_EVENTS` (256),
        // while the healthy subscriber received all 320 events with zero loss!
        assert!(
            !server.clients.contains_key(stalled_id),
            "stalled client must be disconnected once > {MAX_QUEUED_EVENTS} messages queue up"
        );
        assert!(server.clients.contains_key(healthy_id));
        assert_eq!(received_healthy_lines, 320);

        let _ = std::fs::remove_file(&sock_path);
        Ok(())
    }

    #[test]
    fn event_stream_handshake_and_four_initial_snapshots_wire_order() -> Result<(), String> {
        let (mut srv_side, cli_side) = UnixStream::pair().map_err(|e| e.to_string())?;
        let handshake: Reply = Ok(Response::Handled);
        let snaps = [
            Event::OutputsChanged {
                outputs: Vec::new(),
            },
            Event::WorkspacesChanged {
                workspaces: Vec::new(),
            },
            Event::WindowsChanged {
                windows: Vec::new(),
            },
            Event::ThemeChanged {
                theme: ThemeGpuUniforms::default(),
            },
        ];

        srv_side
            .write_all(&encode_ndjson_line(&handshake).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        for s in &snaps {
            srv_side
                .write_all(&encode_ndjson_line(s).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        }
        drop(srv_side);

        let mut reader = BufReader::new(cli_side);
        let mut lines = Vec::new();
        loop {
            let mut l = String::new();
            let n = reader.read_line(&mut l).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            lines.push(l);
        }

        assert_eq!(lines.len(), 5);
        assert_eq!(
            lines.first().map(|s| s.trim()),
            Some(r#"{"Ok":{"type":"handled"}}"#)
        );
        let req_check: Request =
            serde_json::from_str(r#"{"cmd":"event_stream"}"#).map_err(|e| e.to_string())?;
        assert_eq!(req_check, Request::EventStream);

        for (raw, expected) in lines.iter().skip(1).zip(&snaps) {
            let parsed: Event = serde_json::from_str(raw).map_err(|e| e.to_string())?;
            assert_eq!(&parsed, expected);
        }

        Ok(())
    }

    #[test]
    fn intra_tick_coalescer_deduplicates_rapid_window_and_urgency_updates() -> Result<(), String> {
        let event_loop: EventLoop<'static, State> =
            EventLoop::try_new().map_err(|e| e.to_string())?;
        let loop_handle = event_loop.handle();
        let sock_path = temp_sock_path("coalesce");
        let mut server = IpcServerState::bind_and_register(sock_path.clone(), &loop_handle)?;

        let mut win_arena: slotmap::SlotMap<soopr_core::id::WindowId, ()> =
            slotmap::SlotMap::with_key();
        let transient_win = win_arena.insert(());
        let kept_win = win_arena.insert(());

        // Window opened AND closed within the exact same tick -> removed from `changed_windows`,
        // leaving only one `closed_windows` entry.
        server.mark_window_changed(transient_win);
        server.mark_window_changed(kept_win);
        server.mark_window_changed(kept_win);
        server.mark_window_closed(transient_win);

        // Multiple urgency toggles on the same window collapse to the latest state.
        server.mark_window_urgency(kept_win, true);
        server.mark_window_urgency(kept_win, false);

        assert!(!server.pending.changed_windows.contains(&transient_win));
        assert_eq!(server.pending.changed_windows.len(), 1);
        assert_eq!(server.pending.closed_windows.len(), 1);
        assert_eq!(
            server
                .pending
                .urgency_changes
                .get(&slotmap::Key::data(&kept_win).as_ffi()),
            Some(&false)
        );

        let _ = std::fs::remove_file(&sock_path);
        Ok(())
    }

    fn stub_ipc_client(stream: std::os::unix::net::UnixStream) -> IpcClient {
        IpcClient {
            stream,
            read_buf: Vec::new(),
            out_queue: std::collections::VecDeque::new(),
            front_written_offset: 0,
            queued_bytes: 0,
            is_event_stream: false,
            want_write: std::rc::Rc::new(std::cell::Cell::new(false)),
            token: None,
        }
    }

    #[test]
    fn rt01_ipc_socket_is_bound_private_at_0600() -> Result<(), String> {
        let event_loop: EventLoop<'static, State> =
            EventLoop::try_new().map_err(|e| e.to_string())?;
        let sock_path = temp_sock_path("mode");
        let _server = IpcServerState::bind_and_register(sock_path.clone(), &event_loop.handle())?;

        let mode = std::fs::metadata(&sock_path)
            .map_err(|e| format!("metadata failed: {e}"))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let _ = std::fs::remove_file(&sock_path);
        Ok(())
    }

    #[test]
    fn rt02_ipc_client_cap_rejects_excess_peers_but_accepts_same_uid() -> Result<(), String> {
        let (_loop, _display, mut state) = State::new_headless_for_test()?;
        let sock_path = temp_sock_path("cap");
        let listener = std::os::unix::net::UnixListener::bind(&sock_path)
            .map_err(|e| format!("bind failed: {e}"))?;

        let connect = || -> Result<(std::os::unix::net::UnixStream, std::os::unix::net::UnixStream), String> {
            let client =
                std::os::unix::net::UnixStream::connect(&sock_path).map_err(|e| e.to_string())?;
            let (server, _) = listener.accept().map_err(|e| e.to_string())?;
            Ok((client, server))
        };

        // A same-uid peer passes the `SO_PEERCRED` gate.
        let (first_client, first_server) = connect()?;
        let first_id = state.register_ipc_stream(first_client)?;
        assert!(state.core.ipc.clients.contains_key(first_id));
        let _ = first_server;

        // Fill the remaining budget with live same-uid clients.
        for _ in 1..MAX_CONCURRENT_IPC_CLIENTS {
            let (_client, server) = connect()?;
            state.core.ipc.clients.insert(stub_ipc_client(server));
        }

        // One over the cap is refused outright instead of growing the accept loop unbounded.
        assert_eq!(state.core.ipc.clients.len(), MAX_CONCURRENT_IPC_CLIENTS);
        let (overflow, _overflow_server) = connect()?;
        let err = match state.register_ipc_stream(overflow) {
            Ok(_) => panic!("cap must reject the extra client"),
            Err(err) => err,
        };
        assert!(err.contains("cap"), "unexpected rejection: {err}");

        let _ = std::fs::remove_file(&sock_path);
        Ok(())
    }
}

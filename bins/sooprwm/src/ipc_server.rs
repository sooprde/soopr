use std::{
    cell::Cell,
    collections::VecDeque,
    fs,
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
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
    load_and_validate_config, parse_and_validate_str, persist_dotted_key_atomic,
    set_dotted_key_preserving_format,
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
    WindowModeInfo, WorkspaceInfo, encode_ndjson_line,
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
    #[cfg(test)]
    #[must_use]
    pub fn disabled_for_test() -> Self {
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
            Request::Windows => Ok(Response::Windows(self.build_ipc_windows())),
            Request::ActiveWindow => Ok(Response::ActiveWindow(self.build_ipc_active_window())),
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
                    match persist_dotted_key_atomic(
                        &self.core.config_path,
                        &dotted_key,
                        &toml_value,
                    ) {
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
                self.core.clock.sync_live();
                let now = self.core.clock.now();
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
                self.core.active_theme = theme;
                match &mut self.backend {
                    Backend::Winit(wb) => {
                        wb.full_redraw = 4;
                    }
                    Backend::Tty(_) => {
                        for (_, out_rt) in &mut self.core.outputs {
                            out_rt.damage_tracker =
                                smithay::backend::renderer::damage::OutputDamageTracker::from_output(
                                    &out_rt.output,
                                );
                        }
                    }
                    #[cfg(test)]
                    Backend::Headless => {}
                }
                for out_rt in self.core.outputs.values_mut() {
                    out_rt.blur_state.mark_xray_dirty();
                }
                self.core.ipc.mark_theme_changed();
                self.sync_layout_and_focus();
                Ok(Response::Handled)
            }
            Request::EventStream => Ok(Response::Handled),
        }
    }

    fn execute_ipc_dispatch(&mut self, action: Action) -> Result<(), String> {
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
                self.core.focused_on_demand_layer = None;
                if let Some(ws_id) = self.core.layout.window_workspace(&win_id)
                    && let Some(ws) = self.core.layout.workspaces.get(ws_id)
                {
                    match &ws.kind {
                        WorkspaceKind::Regular(num) => {
                            let n = *num;
                            self.core.layout.apply(LayoutOp::SwitchWorkspace {
                                output: None,
                                index: n,
                            });
                        }
                        WorkspaceKind::Special(name) => {
                            if self.core.layout.active_special_workspace != Some(ws_id) {
                                let nm = name.clone();
                                self.core
                                    .layout
                                    .apply(LayoutOp::ToggleSpecialWorkspace { name: nm });
                            }
                        }
                    }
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
            Action::CloseActive => {
                if let Some(win_id) = self.core.focused_window
                    && let Some(win) = self.core.windows.get(win_id)
                {
                    win.toplevel.send_close();
                }
                Ok(())
            }
            Action::CloseWindow { id } => {
                let win_id = self
                    .find_window_by_raw_id(id)
                    .ok_or_else(|| format!("no window with id {id}"))?;
                if let Some(win) = self.core.windows.get(win_id) {
                    win.toplevel.send_close();
                }
                Ok(())
            }
            Action::ToggleFloating => {
                if let Some(win_id) = self.core.focused_window {
                    self.core.layout.apply(LayoutOp::SetMode {
                        window: win_id,
                        mode: TargetMode::ToggleFloating,
                    });
                    self.sync_layout_and_focus();
                }
                Ok(())
            }
            Action::ToggleFullscreen => {
                if let Some(win_id) = self.core.focused_window {
                    self.core.layout.apply(LayoutOp::SetMode {
                        window: win_id,
                        mode: TargetMode::ToggleFullscreen,
                    });
                    self.sync_layout_and_focus();
                }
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

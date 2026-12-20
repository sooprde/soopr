//! Standalone clean-room server implementation of `ext-workspace-v1` (version 1) for Waybar 0.14+
//! `ext/workspaces` and standard Wayland bars (`01_ARCHITECTURE.md` §5.1 & `04_IMPLEMENTATION_PLAN.md` M3a).
//!
//! **Critical Contract:** Uses `smithay::wayland::{GlobalDispatch2, Dispatch2}` on local UserData
//! types so it composes seamlessly with `smithay::delegate_dispatch2!(State)` without conflicting
//! trait implementations.

use indexmap::{IndexMap, IndexSet};
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::ext::workspace::v1::server::{
            ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1, GroupCapabilities},
            ext_workspace_handle_v1::{
                self, ExtWorkspaceHandleV1, State as ExtWorkspaceState, WorkspaceCapabilities,
            },
            ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, New, Resource,
            backend::{ClientId, GlobalId, ObjectId},
            protocol::wl_output::WlOutput,
        },
    },
    wayland::{Dispatch2, GlobalDispatch2},
};
use soopr_core::{
    id::{OutputId, WorkspaceId},
    layout::{LayoutOp, workspace::WorkspaceKind},
};

use crate::state::State;

/// Global user-data for `ext_workspace_manager_v1` implementing [`GlobalDispatch2`].
#[derive(Debug, Default)]
pub struct ExtWorkspaceGlobalData;

/// Instance user-data for `ext_workspace_manager_v1` implementing [`Dispatch2`].
#[derive(Debug, Default)]
pub struct ExtWorkspaceManagerUserData;

/// Instance user-data for `ext_workspace_group_handle_v1` implementing [`Dispatch2`].
#[derive(Debug, Clone, Copy)]
pub struct ExtWorkspaceGroupUserData {
    pub output_id: OutputId,
}

/// Instance user-data for `ext_workspace_handle_v1` implementing [`Dispatch2`].
#[derive(Debug, Clone, Copy)]
pub struct ExtWorkspaceHandleUserData {
    pub workspace_id: WorkspaceId,
}

#[derive(Debug, Clone)]
enum PendingWorkspaceRequest {
    Activate(WorkspaceId),
    Deactivate(WorkspaceId),
    Assign {
        workspace_id: WorkspaceId,
        target_output: OutputId,
    },
}

#[derive(Debug)]
struct ClientGroupRecord {
    handle: ExtWorkspaceGroupHandleV1,
    entered_outputs: IndexSet<ObjectId>,
}

#[derive(Debug)]
struct ClientWorkspaceRecord {
    handle: ExtWorkspaceHandleV1,
    assigned_group: Option<OutputId>,
    sent_name: String,
    sent_coords: Vec<u8>,
    sent_state: ExtWorkspaceState,
    sent_caps: WorkspaceCapabilities,
}

#[derive(Debug)]
struct ExtWorkspaceClientSession {
    manager: ExtWorkspaceManagerV1,
    groups: IndexMap<OutputId, ClientGroupRecord>,
    workspaces: IndexMap<WorkspaceId, ClientWorkspaceRecord>,
    pending_requests: Vec<PendingWorkspaceRequest>,
}

#[derive(Debug, Clone)]
struct DesiredWorkspaceSnapshot {
    id: WorkspaceId,
    stable_id: String,
    name: String,
    coords: Vec<u8>,
    state: ExtWorkspaceState,
    caps: WorkspaceCapabilities,
    group: Option<OutputId>,
}

/// Compositor-wide state for `ext-workspace-v1` stored inside `WaylandProtocolStates`.
#[derive(Debug)]
pub struct ExtWorkspaceManagerState {
    #[expect(
        dead_code,
        reason = "Retains ext_workspace_manager_v1 GlobalId for Display lifetime"
    )]
    global: GlobalId,
    sessions: IndexMap<ObjectId, ExtWorkspaceClientSession>,
}

impl ExtWorkspaceManagerState {
    #[must_use]
    pub fn new(display_handle: &DisplayHandle) -> Self {
        let global = display_handle
            .create_global::<State, ExtWorkspaceManagerV1, _>(1, ExtWorkspaceGlobalData);
        Self {
            global,
            sessions: IndexMap::new(),
        }
    }
}

impl GlobalDispatch2<ExtWorkspaceManagerV1, State> for ExtWorkspaceGlobalData {
    /// Workspace introspection/control is privileged: hidden from sandboxed clients.
    fn can_view(&self, client: &Client) -> bool {
        crate::protocols::sandbox::client_is_trusted(client)
    }

    fn bind(
        &self,
        state: &mut State,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ExtWorkspaceManagerV1>,
        data_init: &mut DataInit<'_, State>,
    ) {
        let manager = data_init.init(resource, ExtWorkspaceManagerUserData);
        let mgr_id = manager.id();

        let session = ExtWorkspaceClientSession {
            manager,
            groups: IndexMap::new(),
            workspaces: IndexMap::new(),
            pending_requests: Vec::new(),
        };
        state
            .core
            .protocols
            .ext_workspace_state
            .sessions
            .insert(mgr_id.clone(), session);

        state.sync_single_ext_workspace_session(dh, Some(client), &mgr_id, true);
    }
}

impl Dispatch2<ExtWorkspaceManagerV1, State> for ExtWorkspaceManagerUserData {
    fn request(
        &self,
        state: &mut State,
        _client: &Client,
        manager: &ExtWorkspaceManagerV1,
        request: ext_workspace_manager_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            ext_workspace_manager_v1::Request::Commit => {
                let pending = state
                    .core
                    .protocols
                    .ext_workspace_state
                    .sessions
                    .get_mut(&manager.id())
                    .map(|s| std::mem::take(&mut s.pending_requests))
                    .unwrap_or_default();

                if !pending.is_empty() {
                    state.apply_ext_workspace_requests(pending);
                }
            }
            ext_workspace_manager_v1::Request::Stop => {
                if let Some(mut session) = state
                    .core
                    .protocols
                    .ext_workspace_state
                    .sessions
                    .shift_remove(&manager.id())
                {
                    session.pending_requests.clear();
                    session.manager.finished();
                }
            }
            _ => {}
        }
    }

    fn destroyed(&self, state: &mut State, _client: ClientId, resource: &ExtWorkspaceManagerV1) {
        state
            .core
            .protocols
            .ext_workspace_state
            .sessions
            .shift_remove(&resource.id());
    }
}

impl Dispatch2<ExtWorkspaceGroupHandleV1, State> for ExtWorkspaceGroupUserData {
    fn request(
        &self,
        _state: &mut State,
        _client: &Client,
        _resource: &ExtWorkspaceGroupHandleV1,
        request: ext_workspace_group_handle_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            ext_workspace_group_handle_v1::Request::CreateWorkspace { .. } => {
                // `GroupCapabilities` is advertised as `empty()` (fixed 1..=10 pool + named scratchpads);
                // per spec, unsupported `create_workspace` requests are cleanly ignored.
            }
            ext_workspace_group_handle_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch2<ExtWorkspaceHandleV1, State> for ExtWorkspaceHandleUserData {
    fn request(
        &self,
        state: &mut State,
        client: &Client,
        resource: &ExtWorkspaceHandleV1,
        request: ext_workspace_handle_v1::Request,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, State>,
    ) {
        match request {
            ext_workspace_handle_v1::Request::Activate => {
                enqueue_request_for_handle(
                    &mut state.core.protocols.ext_workspace_state,
                    client,
                    resource,
                    PendingWorkspaceRequest::Activate(self.workspace_id),
                );
            }
            ext_workspace_handle_v1::Request::Deactivate => {
                enqueue_request_for_handle(
                    &mut state.core.protocols.ext_workspace_state,
                    client,
                    resource,
                    PendingWorkspaceRequest::Deactivate(self.workspace_id),
                );
            }
            ext_workspace_handle_v1::Request::Assign { workspace_group } => {
                if let Some(group_data) = workspace_group.data::<ExtWorkspaceGroupUserData>() {
                    enqueue_request_for_handle(
                        &mut state.core.protocols.ext_workspace_state,
                        client,
                        resource,
                        PendingWorkspaceRequest::Assign {
                            workspace_id: self.workspace_id,
                            target_output: group_data.output_id,
                        },
                    );
                }
            }
            ext_workspace_handle_v1::Request::Remove
            | ext_workspace_handle_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

fn enqueue_request_for_handle(
    ext_state: &mut ExtWorkspaceManagerState,
    client: &Client,
    handle: &ExtWorkspaceHandleV1,
    req: PendingWorkspaceRequest,
) {
    for session in ext_state.sessions.values_mut() {
        if session.manager.client().as_ref() == Some(client)
            && session.workspaces.values().any(|rec| rec.handle == *handle)
        {
            session.pending_requests.push(req);
            return;
        }
    }
}

impl State {
    /// Atomically executes queued client workspace requests upon `ext_workspace_manager_v1.commit`.
    fn apply_ext_workspace_requests(&mut self, requests: Vec<PendingWorkspaceRequest>) {
        let mut mutated = false;

        for req in requests {
            match req {
                PendingWorkspaceRequest::Activate(ws_id) => {
                    let Some(kind) = self
                        .core
                        .layout
                        .workspaces
                        .get(ws_id)
                        .map(|ws| ws.kind.clone())
                    else {
                        continue;
                    };
                    match kind {
                        WorkspaceKind::Regular(num) => {
                            let preferred_out = self
                                .core
                                .layout
                                .monitors
                                .iter()
                                .find_map(|(&oid, mon)| {
                                    (mon.active_workspace == ws_id
                                        || mon.previous_workspace == Some(ws_id))
                                    .then_some(oid)
                                })
                                .or(self.core.layout.focused_output);
                            self.core.layout.apply(LayoutOp::SwitchWorkspace {
                                output: preferred_out,
                                index: num,
                            });
                            mutated = true;
                        }
                        WorkspaceKind::Special(name) => {
                            if self.core.layout.active_special_workspace != Some(ws_id) {
                                self.core
                                    .layout
                                    .apply(LayoutOp::ToggleSpecialWorkspace { name });
                                mutated = true;
                            }
                        }
                    }
                }
                PendingWorkspaceRequest::Deactivate(ws_id) => {
                    if self.core.layout.active_special_workspace == Some(ws_id)
                        && let Some(WorkspaceKind::Special(name)) = self
                            .core
                            .layout
                            .workspaces
                            .get(ws_id)
                            .map(|ws| ws.kind.clone())
                    {
                        self.core
                            .layout
                            .apply(LayoutOp::ToggleSpecialWorkspace { name });
                        mutated = true;
                    }
                }
                PendingWorkspaceRequest::Assign {
                    workspace_id,
                    target_output,
                } => {
                    if let Some(WorkspaceKind::Regular(num)) = self
                        .core
                        .layout
                        .workspaces
                        .get(workspace_id)
                        .map(|ws| ws.kind.clone())
                        && self.core.layout.monitors.contains_key(&target_output)
                    {
                        self.core.layout.apply(LayoutOp::SwitchWorkspace {
                            output: Some(target_output),
                            index: num,
                        });
                        mutated = true;
                    }
                }
            }
        }

        if mutated {
            self.core.dismiss_launcher();
            self.sync_layout_and_focus();
        }
    }

    /// Synchronizes all connected `ext_workspace_manager_v1` clients with current output groups and
    /// workspace `Active` / `Urgent` / `Hidden` state flags.
    pub fn sync_ext_workspaces(&mut self) {
        if self.core.protocols.ext_workspace_state.sessions.is_empty() {
            return;
        }
        let dh = self.core.display_handle.clone();
        let mgr_ids: Vec<ObjectId> = self
            .core
            .protocols
            .ext_workspace_state
            .sessions
            .keys()
            .cloned()
            .collect();

        for mgr_id in mgr_ids {
            let client_opt = self.core.display_handle.get_client(mgr_id.clone()).ok();
            self.sync_single_ext_workspace_session(&dh, client_opt.as_ref(), &mgr_id, false);
        }
    }

    /// Emits `output_enter` + `done` when a client binds a `wl_output` global *after* having
    /// already bound `ext_workspace_manager_v1` (`ext-workspace-v1.xml` §output_enter).
    pub fn notify_ext_workspace_output_bound(&mut self, output: &Output, wl_output: &WlOutput) {
        let Some(out_id) = self
            .core
            .outputs
            .iter()
            .find_map(|(id, rt)| (rt.output == *output).then_some(id))
        else {
            return;
        };
        let Some(bound_client) = wl_output.client() else {
            return;
        };

        for session in self
            .core
            .protocols
            .ext_workspace_state
            .sessions
            .values_mut()
        {
            if session.manager.client().as_ref() != Some(&bound_client) {
                continue;
            }
            if let Some(group_rec) = session.groups.get_mut(&out_id)
                && group_rec.entered_outputs.insert(wl_output.id())
            {
                group_rec.handle.output_enter(wl_output);
                session.manager.done();
            }
        }
    }

    fn sync_single_ext_workspace_session(
        &mut self,
        dh: &DisplayHandle,
        client_opt: Option<&Client>,
        mgr_id: &ObjectId,
        force_done: bool,
    ) {
        let desired_outputs: Vec<(OutputId, Output)> = self
            .core
            .layout
            .monitors
            .keys()
            .filter_map(|&oid| {
                self.core
                    .outputs
                    .get(oid)
                    .map(|rt| (oid, rt.output.clone()))
            })
            .collect();
        let desired_workspaces = self.collect_desired_ext_workspaces();

        let Some(session) = self
            .core
            .protocols
            .ext_workspace_state
            .sessions
            .get_mut(mgr_id)
        else {
            return;
        };
        let Some(client) = client_opt.cloned().or_else(|| session.manager.client()) else {
            return;
        };

        let mut emitted_any = force_done;

        // 1. Create workspace groups for any newly connected outputs & ensure `output_enter` sent.
        for (out_id, smithay_out) in &desired_outputs {
            if let Some(existing_group) = session.groups.get_mut(out_id) {
                for wl_out in smithay_out.client_outputs(&client) {
                    if existing_group.entered_outputs.insert(wl_out.id()) {
                        existing_group.handle.output_enter(&wl_out);
                        emitted_any = true;
                    }
                }
            } else if let Ok(group_handle) = client
                .create_resource::<ExtWorkspaceGroupHandleV1, _, State>(
                    dh,
                    session.manager.version(),
                    ExtWorkspaceGroupUserData { output_id: *out_id },
                )
            {
                session.manager.workspace_group(&group_handle);
                group_handle.capabilities(GroupCapabilities::empty());

                let mut entered_outputs = IndexSet::new();
                for wl_out in smithay_out.client_outputs(&client) {
                    entered_outputs.insert(wl_out.id());
                    group_handle.output_enter(&wl_out);
                }

                session.groups.insert(
                    *out_id,
                    ClientGroupRecord {
                        handle: group_handle,
                        entered_outputs,
                    },
                );
                emitted_any = true;
            }
        }

        // 2. Create workspace handles for any newly registered workspaces.
        let desired_ws_map: IndexMap<WorkspaceId, DesiredWorkspaceSnapshot> = desired_workspaces
            .into_iter()
            .map(|snap| (snap.id, snap))
            .collect();

        for (&ws_id, snap) in &desired_ws_map {
            if !session.workspaces.contains_key(&ws_id)
                && let Ok(ws_handle) = client.create_resource::<ExtWorkspaceHandleV1, _, State>(
                    dh,
                    session.manager.version(),
                    ExtWorkspaceHandleUserData {
                        workspace_id: ws_id,
                    },
                )
            {
                session.manager.workspace(&ws_handle);
                ws_handle.id(snap.stable_id.clone());
                ws_handle.name(snap.name.clone());
                if !snap.coords.is_empty() {
                    ws_handle.coordinates(snap.coords.clone());
                }
                ws_handle.capabilities(snap.caps);
                ws_handle.state(snap.state);

                session.workspaces.insert(
                    ws_id,
                    ClientWorkspaceRecord {
                        handle: ws_handle,
                        assigned_group: None,
                        sent_name: snap.name.clone(),
                        sent_coords: snap.coords.clone(),
                        sent_state: snap.state,
                        sent_caps: snap.caps,
                    },
                );
                emitted_any = true;
            }
        }

        // 3. Emit `workspace_leave` FIRST for any workspace leaving its old group (including removed workspaces/groups!).
        for (&ws_id, rec) in &mut session.workspaces {
            let new_group = desired_ws_map.get(&ws_id).and_then(|s| s.group);
            if let Some(old_group_id) = rec.assigned_group
                && Some(old_group_id) != new_group
            {
                if let Some(old_group) = session.groups.get(&old_group_id) {
                    old_group.handle.workspace_leave(&rec.handle);
                    emitted_any = true;
                }
                rec.assigned_group = None;
            }
        }

        // 4. Remove destroyed workspaces now that they belong to no group (`ext-workspace-v1.xml` §removed).
        let stale_ws_ids: Vec<WorkspaceId> = session
            .workspaces
            .keys()
            .copied()
            .filter(|id| !desired_ws_map.contains_key(id))
            .collect();
        for stale_ws in stale_ws_ids {
            if let Some(removed_ws) = session.workspaces.shift_remove(&stale_ws) {
                removed_ws.handle.removed();
                emitted_any = true;
            }
        }

        // 5. Remove disconnected output groups now that all workspaces left them (`ext-workspace-v1.xml` §removed).
        let active_out_ids: IndexSet<OutputId> =
            desired_outputs.iter().map(|(id, _)| *id).collect();
        let stale_out_ids: Vec<OutputId> = session
            .groups
            .keys()
            .copied()
            .filter(|id| !active_out_ids.contains(id))
            .collect();
        for stale_out in stale_out_ids {
            if let Some(removed_group) = session.groups.shift_remove(&stale_out) {
                removed_group.handle.removed();
                emitted_any = true;
            }
        }

        // 6. Emit `workspace_enter` for workspaces entering their target group + diff metadata/state.
        for (&ws_id, snap) in &desired_ws_map {
            let Some(rec) = session.workspaces.get_mut(&ws_id) else {
                continue;
            };

            if let Some(target_group_id) = snap.group
                && rec.assigned_group != Some(target_group_id)
                && let Some(target_group) = session.groups.get(&target_group_id)
            {
                target_group.handle.workspace_enter(&rec.handle);
                rec.assigned_group = Some(target_group_id);
                emitted_any = true;
            }

            if rec.sent_name != snap.name {
                rec.handle.name(snap.name.clone());
                rec.sent_name.clone_from(&snap.name);
                emitted_any = true;
            }
            if rec.sent_coords != snap.coords {
                rec.handle.coordinates(snap.coords.clone());
                rec.sent_coords.clone_from(&snap.coords);
                emitted_any = true;
            }
            if rec.sent_caps != snap.caps {
                rec.handle.capabilities(snap.caps);
                rec.sent_caps = snap.caps;
                emitted_any = true;
            }
            if rec.sent_state != snap.state {
                rec.handle.state(snap.state);
                rec.sent_state = snap.state;
                emitted_any = true;
            }
        }

        // 7. Commit atomic event batch with `done()`.
        if emitted_any {
            session.manager.done();
        }
    }

    fn collect_desired_ext_workspaces(&self) -> Vec<DesiredWorkspaceSnapshot> {
        compute_ext_workspace_snapshots(&self.core.layout, |wid| {
            self.core
                .windows
                .get(wid)
                .is_some_and(|w| w.is_mapped && w.is_urgent)
        })
    }
}

fn encode_workspace_coordinates(coords: &[u32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(coords.len().saturating_mul(std::mem::size_of::<u32>()));
    for &coord in coords {
        bytes.extend_from_slice(&coord.to_ne_bytes());
    }
    bytes
}

fn compute_ext_workspace_snapshots<F>(
    layout: &soopr_core::layout::Layout<soopr_core::id::WindowId>,
    mut is_window_urgent: F,
) -> Vec<DesiredWorkspaceSnapshot>
where
    F: FnMut(soopr_core::id::WindowId) -> bool,
{
    let fallback_group = layout
        .focused_output
        .filter(|id| layout.monitors.contains_key(id))
        .or_else(|| layout.monitors.keys().next().copied());

    let mut list = Vec::with_capacity(layout.workspaces.len());

    // 1. Regular numbered workspaces `1..=10` in strict ascending numeric order (`[1]..=[10]`).
    // Empty inactive workspaces are omitted dynamically (emitting `workspace_leave` + `removed()`
    // on exit) so bars only display active or populated workspaces (`1`, `. 2`, `. . . 4 .`).
    let mut regular_entries: Vec<(u8, WorkspaceId)> = layout
        .numbered_workspaces
        .iter()
        .map(|(&num, &ws_id)| (num, ws_id))
        .collect();
    regular_entries.sort_unstable_by_key(|&(num, _)| num);

    for (num, ws_id) in regular_entries {
        let Some(ws) = layout.workspaces.get(ws_id) else {
            continue;
        };
        let active_out = layout
            .monitors
            .iter()
            .find_map(|(&oid, mon)| (mon.active_workspace == ws_id).then_some(oid));
        let has_windows = !ws.elements.is_empty();
        if active_out.is_none() && !has_windows {
            continue;
        }

        let prev_out = layout
            .monitors
            .iter()
            .find_map(|(&oid, mon)| (mon.previous_workspace == Some(ws_id)).then_some(oid));

        let is_urgent = ws.elements.keys().any(|&wid| is_window_urgent(wid));

        let mut state_flags = ExtWorkspaceState::empty();
        if active_out.is_some() {
            state_flags |= ExtWorkspaceState::Active;
        }
        if is_urgent {
            state_flags |= ExtWorkspaceState::Urgent;
        }

        let mut caps = WorkspaceCapabilities::Activate;
        if layout.monitors.len() > 1 {
            caps |= WorkspaceCapabilities::Assign;
        }

        list.push(DesiredWorkspaceSnapshot {
            id: ws_id,
            stable_id: format!("{num:02}"),
            name: num.to_string(),
            coords: encode_workspace_coordinates(&[u32::from(num)]),
            state: state_flags,
            caps,
            group: active_out.or(prev_out).or(fallback_group),
        });
    }

    // 2. Named Special / Scratchpad workspaces (`Hidden` while closed, `Active` while open).
    for (name, &ws_id) in &layout.special_workspaces {
        let Some(ws) = layout.workspaces.get(ws_id) else {
            continue;
        };
        let is_open = layout.active_special_workspace == Some(ws_id);
        let is_urgent = ws.elements.keys().any(|&wid| is_window_urgent(wid));

        let mut state_flags = if is_open {
            ExtWorkspaceState::Active
        } else {
            ExtWorkspaceState::Hidden
        };
        if is_urgent {
            state_flags |= ExtWorkspaceState::Urgent;
        }

        list.push(DesiredWorkspaceSnapshot {
            id: ws_id,
            stable_id: format!("special:{name}"),
            name: format!("special:{name}"),
            coords: Vec::new(),
            state: state_flags,
            caps: WorkspaceCapabilities::Activate | WorkspaceCapabilities::Deactivate,
            group: fallback_group,
        });
    }

    list
}

#[cfg(test)]
mod tests {
    use slotmap::SlotMap;
    use smithay::reexports::wayland_protocols::ext::workspace::v1::server::ext_workspace_handle_v1::State as ExtWorkspaceState;
    use soopr_core::{
        geometry::{LogicalRect, OutputScale},
        id::{OutputId, WindowId},
        layout::{ElementInfo, Layout, LayoutOp, WorkspaceTarget},
    };

    use super::{compute_ext_workspace_snapshots, encode_workspace_coordinates};

    #[test]
    fn ext_workspace_snapshots_track_active_urgent_and_hidden_states() {
        let mut out_arena: SlotMap<OutputId, ()> = SlotMap::with_key();
        let mut win_arena: SlotMap<WindowId, ()> = SlotMap::with_key();
        let out_a = out_arena.insert(());
        let urgent_win = win_arena.insert(());
        let scratch_win = win_arena.insert(());

        let mut layout: Layout<WindowId> = Layout::default();
        layout.apply(LayoutOp::AddOutput {
            id: out_a,
            logical_rect: LogicalRect::new(0.0, 0.0, 1920.0, 1080.0),
            scale: OutputScale::new(1.0),
        });

        // Initially only workspace 1 is active and all others are empty -> only `1` is advertised!
        let initial_snaps = compute_ext_workspace_snapshots(&layout, |_| false);
        assert_eq!(initial_snaps.len(), 1);
        if let Some(first) = initial_snaps.first() {
            assert_eq!(first.name, "1");
            assert_eq!(first.stable_id, "01");
            assert_eq!(first.coords, encode_workspace_coordinates(&[1]));
            assert!(first.state.contains(ExtWorkspaceState::Active));
        }

        // Place `urgent_win` on workspace 3 (off-screen) and `scratch_win` on `special:scratch` (closed).
        let ws3 = layout.ensure_workspace_target(&WorkspaceTarget::Number(3));
        layout.apply(LayoutOp::InsertTiled {
            window: urgent_win,
            info: ElementInfo::default(),
            target_ws: Some(ws3),
        });

        let ws_scratch =
            layout.ensure_workspace_target(&WorkspaceTarget::Special(String::from("scratch")));
        layout.apply(LayoutOp::InsertFloating {
            window: scratch_win,
            info: ElementInfo::default(),
            rect: None,
            center: true,
            target_ws: Some(ws_scratch),
        });

        let snaps = compute_ext_workspace_snapshots(&layout, |wid| wid == urgent_win);
        let regular_names: Vec<&str> = snaps
            .iter()
            .filter(|s| !s.name.starts_with("special:"))
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(regular_names, vec!["1", "3"]);

        let snap_ws1 = snaps.iter().find(|s| s.name == "1");
        assert!(snap_ws1.is_some());
        if let Some(s1) = snap_ws1 {
            assert!(s1.state.contains(ExtWorkspaceState::Active));
            assert!(!s1.state.contains(ExtWorkspaceState::Hidden));
            assert_eq!(s1.group, Some(out_a));
        }

        let snap_ws3 = snaps.iter().find(|s| s.name == "3");
        assert!(snap_ws3.is_some());
        if let Some(s3) = snap_ws3 {
            assert!(!s3.state.contains(ExtWorkspaceState::Active));
            assert!(s3.state.contains(ExtWorkspaceState::Urgent));
            assert_eq!(s3.coords, encode_workspace_coordinates(&[3]));
        }

        // Closed special workspace MUST carry `Hidden` flag (`ext-workspace-v1.xml` §state.hidden).
        let snap_spec = snaps.iter().find(|s| s.name == "special:scratch");
        assert!(snap_spec.is_some());
        if let Some(sp) = snap_spec {
            assert!(sp.state.contains(ExtWorkspaceState::Hidden));
            assert!(!sp.state.contains(ExtWorkspaceState::Active));
        }

        // Opening `special:scratch` flips its state from `Hidden` to `Active`.
        layout.apply(LayoutOp::ToggleSpecialWorkspace {
            name: String::from("scratch"),
        });
        let snaps_open = compute_ext_workspace_snapshots(&layout, |_| false);
        if let Some(sp_open) = snaps_open.iter().find(|s| s.name == "special:scratch") {
            assert!(sp_open.state.contains(ExtWorkspaceState::Active));
            assert!(!sp_open.state.contains(ExtWorkspaceState::Hidden));
        }
    }

    #[test]
    fn ext_workspace_dynamic_visibility_and_numeric_1_to_10_ordering() {
        let mut out_arena: SlotMap<OutputId, ()> = SlotMap::with_key();
        let mut win_arena: SlotMap<WindowId, ()> = SlotMap::with_key();
        let out_a = out_arena.insert(());

        let mut layout: Layout<WindowId> = Layout::default();
        layout.apply(LayoutOp::AddOutput {
            id: out_a,
            logical_rect: LogicalRect::new(0.0, 0.0, 1920.0, 1080.0),
            scale: OutputScale::new(1.0),
        });

        // Populate workspaces 1, 2, 3, 5, and 10, then switch active focus to workspace 4 (`. . . 4 . .`).
        for num in [1_u8, 2, 3, 5, 10] {
            let ws_id = layout.ensure_workspace_target(&WorkspaceTarget::Number(num));
            let win = win_arena.insert(());
            layout.apply(LayoutOp::InsertTiled {
                window: win,
                info: ElementInfo::default(),
                target_ws: Some(ws_id),
            });
        }
        layout.apply(LayoutOp::SwitchWorkspace {
            output: Some(out_a),
            index: 4,
        });

        let snaps = compute_ext_workspace_snapshots(&layout, |_| false);
        let names: Vec<&str> = snaps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["1", "2", "3", "4", "5", "10"]);

        let ids: Vec<&str> = snaps.iter().map(|s| s.stable_id.as_str()).collect();
        assert_eq!(ids, vec!["01", "02", "03", "04", "05", "10"]);

        for (snap, expected_num) in snaps.iter().zip([1_u32, 2, 3, 4, 5, 10]) {
            assert_eq!(snap.coords, encode_workspace_coordinates(&[expected_num]));
            assert_eq!(
                snap.state.contains(ExtWorkspaceState::Active),
                expected_num == 4
            );
        }

        // Switching away from empty workspace 4 to workspace 2 removes 4 automatically.
        layout.apply(LayoutOp::SwitchWorkspace {
            output: Some(out_a),
            index: 2,
        });
        let snaps_after = compute_ext_workspace_snapshots(&layout, |_| false);
        let names_after: Vec<&str> = snaps_after.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names_after, vec!["1", "2", "3", "5", "10"]);
    }
}

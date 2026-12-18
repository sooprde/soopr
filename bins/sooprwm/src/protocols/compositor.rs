use smallvec::SmallVec;
use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        drm::DrmNode,
        renderer::{ImportDma, sync::Fence, utils::on_commit_buffer_handler},
    },
    desktop::PopupKind,
    reexports::{
        calloop::Interest,
        wayland_server::{
            Client, Resource,
            protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Rectangle},
    wayland::{
        background_effect::{
            BackgroundEffectSurfaceCachedState, Capability as BackgroundCapability,
            ExtBackgroundEffectHandler,
        },
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState,
            RectangleKind, RegionAttributes, SurfaceAttributes, add_blocker, add_pre_commit_hook,
            is_sync_subsurface, with_states,
        },
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf},
        drm_lease::{
            DrmLease, DrmLeaseBuilder, DrmLeaseHandler, DrmLeaseRequest, DrmLeaseState,
            LeaseRejected,
        },
        drm_syncobj::{DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState},
        shm::{ShmHandler, ShmState},
    },
};

use crate::{
    backend::Backend,
    state::{ClientState, State},
};

/// RAII drop guard ensuring every reserved `linux-drm-syncobj-v1` blocker slot on [`ClientState`]
/// is released whether the `eventfd` fires, `insert_source` fails, or the event loop drops it.
struct SyncobjBlockerSlotGuard(Client);

impl Drop for SyncobjBlockerSlotGuard {
    fn drop(&mut self) {
        if let Some(client_state) = self.0.get_data::<ClientState>() {
            client_state.release_syncobj_blocker_slot();
        }
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.core.protocols.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        match client.get_data::<ClientState>() {
            Some(client_state) => &client_state.compositor_state,
            None => {
                // Every client connected via ListeningSocketSource is inserted with `Arc<ClientState>`.
                // Static fallback guarantees zero panics even if an in-process test client omits it.
                static FALLBACK_STATE: std::sync::LazyLock<CompositorClientState> =
                    std::sync::LazyLock::new(CompositorClientState::default);
                &FALLBACK_STATE
            }
        }
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<Self, _>(surface, move |state, _dh, surface| {
            let mut acquire_point = None;
            let maybe_dmabuf = with_states(surface, |surface_data| {
                acquire_point.clone_from(
                    &surface_data
                        .cached_state
                        .get::<DrmSyncobjCachedState>()
                        .pending()
                        .acquire_point,
                );
                surface_data
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .pending()
                    .buffer
                    .as_ref()
                    .and_then(|assignment| match assignment {
                        BufferAssignment::NewBuffer(buffer) => get_dmabuf(buffer).cloned().ok(),
                        _ => None,
                    })
            });

            let Some(dmabuf) = maybe_dmabuf else {
                return;
            };
            let Some(client) = surface.client() else {
                return;
            };

            // 1. Explicit GPU sync (`linux-drm-syncobj-v1`) with hard 64-blocker/client DoS cap.
            if let Some(acquire_point) = acquire_point {
                if acquire_point.is_signaled() {
                    return;
                }
                if let Some(client_state) = client.get_data::<ClientState>()
                    && !client_state.try_acquire_syncobj_blocker_slot()
                {
                    tracing::warn!(
                        max = ClientState::MAX_SYNCOBJ_BLOCKERS_PER_CLIENT,
                        "Client exceeded concurrent linux-drm-syncobj-v1 blocker limit; skipping eventfd allocation"
                    );
                    return;
                }

                let slot_guard = SyncobjBlockerSlotGuard(client.clone());
                if let Ok((blocker, source)) = acquire_point.generate_blocker() {
                    let insert_res =
                        state
                            .core
                            .loop_handle
                            .insert_source(source, move |(), &mut (), data| {
                                let _slot_guard = &slot_guard;
                                let dh = data.core.display_handle.clone();
                                data.client_compositor_state(&client)
                                    .blocker_cleared(data, &dh);
                                Ok(())
                            });
                    if insert_res.is_ok() {
                        add_blocker(surface, blocker);
                    }
                }
                return;
            }

            // 2. Implicit DMA-BUF fence sync on bare-metal KMS when no explicit syncobj was attached.
            if matches!(state.backend, Backend::Tty(_))
                && let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ)
            {
                let insert_res =
                    state
                        .core
                        .loop_handle
                        .insert_source(source, move |(), _dmabuf, data| {
                            let dh = data.core.display_handle.clone();
                            data.client_compositor_state(&client)
                                .blocker_cleared(data, &dh);
                            Ok(())
                        });
                if insert_res.is_ok() {
                    add_blocker(surface, blocker);
                }
            }
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        // The SHM fast path and Smithay consume these attributes. Snapshot
        // before either so frame-callback-only commits keep cached wallpaper.
        let layer_changed = self.core.tracked_layers.contains_key(&surface.id())
            && with_states(surface, |states| {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let attrs = attrs.current();
                attrs.buffer.is_some() || !attrs.damage.is_empty() || attrs.buffer_delta.is_some()
            });
        if !is_sync_subsurface(surface) {
            // Fast-upload and immediately `wl_buffer.release()` `wl_shm` background buffers (`awww` optimization).
            self.preprocess_background_layer_shm_commit(surface);
        }

        on_commit_buffer_handler::<Self>(surface);
        self.backend.early_import(surface);

        if is_sync_subsurface(surface) {
            return;
        }

        self.core.popups.commit(surface);

        if self.handle_lock_surface_commit(surface) {
            return;
        }

        if let Some(&win_id) = self.core.surface_to_window.get(&surface.id()) {
            self.handle_toplevel_commit(win_id);
            return;
        }

        if self.core.tracked_layers.contains_key(&surface.id()) {
            self.handle_layer_surface_commit(surface, layer_changed);
            self.refresh_idle_inhibition();
            return;
        }

        if let Some(popup_kind) = self.core.popups.find_popup(surface) {
            if let PopupKind::Xdg(ref popup) = popup_kind
                && !popup.is_initial_configure_sent()
            {
                self.unconstrain_popup(popup);
                if let Err(err) = popup.send_configure() {
                    tracing::warn!(error = %err, "Failed to send initial xdg_popup configure");
                }
            }
            self.refresh_idle_inhibition();
            self.schedule_all_outputs_redraw();
            return;
        }

        // Unsynchronized subsurface, custom cursor surface, or DnD icon commit.
        self.refresh_idle_inhibition();
        self.schedule_all_outputs_redraw();
    }
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.core.protocols.shm_state
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.core.protocols.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        let imported = match &mut self.backend {
            Backend::Winit(winit_backend) => winit_backend
                .graphics
                .renderer()
                .import_dmabuf(&dmabuf, None)
                .is_ok(),
            Backend::Tty(tty) => {
                let ok = tty
                    .gpus
                    .single_renderer(&tty.render_gpu)
                    .ok()
                    .is_some_and(|mut renderer| renderer.import_dmabuf(&dmabuf, None).is_ok());
                if ok && dmabuf.node().is_none() {
                    // Stamp `render_gpu` on imported client DMA-BUFs so `GbmFramebufferExporter`
                    // with `NodeFilter` accepts them for zero-copy fullscreen direct scanout.
                    dmabuf.set_node(tty.render_gpu);
                }
                ok
            }
            #[cfg(test)]
            Backend::Headless => false,
        };

        // Architectural Invariant #5: Always signal `successful` or `failed` on `ImportNotifier`.
        if imported {
            if let Err(err) = notifier.successful::<Self>() {
                tracing::warn!(error = %err, "Failed to finalize successful DMA-BUF client import");
            }
        } else {
            notifier.failed();
        }
    }
}

impl DrmSyncobjHandler for State {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.core.protocols.drm_syncobj_state.as_mut()
    }
}

impl DrmLeaseHandler for State {
    fn drm_lease_state(&mut self, node: DrmNode) -> &mut DrmLeaseState {
        let Some(lease_state) = self.core.protocols.drm_lease_states.get_mut(&node) else {
            unreachable!(
                "DrmLeaseHandler invoked for uninitialized DrmNode {node:?}; entries in drm_lease_states are never removed"
            );
        };
        lease_state
    }

    fn lease_request(
        &mut self,
        node: DrmNode,
        request: DrmLeaseRequest,
    ) -> Result<DrmLeaseBuilder, LeaseRejected> {
        let Backend::Tty(ref tty) = self.backend else {
            return Err(LeaseRejected::default());
        };
        let dev = tty.devices.get(&node).ok_or_else(LeaseRejected::default)?;
        if request.connectors.is_empty() {
            return Err(LeaseRejected::default());
        }

        let drm_device = dev.drm_output_manager.device();
        let mut builder = DrmLeaseBuilder::new(drm_device);
        for conn in request.connectors {
            let Some((_, crtc)) = dev
                .non_desktop_connectors
                .iter()
                .find(|(handle, _)| *handle == conn)
            else {
                tracing::warn!(
                    ?node,
                    ?conn,
                    "Denied wp_drm_lease_v1 request targeting desktop connector"
                );
                return Err(LeaseRejected::default());
            };

            builder.add_connector(conn);
            builder.add_crtc(*crtc);

            let planes = drm_device.planes(crtc).map_err(LeaseRejected::with_cause)?;
            let (primary_plane, primary_claim) = planes
                .primary
                .iter()
                .find_map(|plane| {
                    drm_device
                        .claim_plane(plane.handle, *crtc)
                        .map(|claim| (plane, claim))
                })
                .ok_or_else(LeaseRejected::default)?;
            builder.add_plane(primary_plane.handle, primary_claim);

            if let Some((cursor_plane, cursor_claim)) = planes.cursor.iter().find_map(|plane| {
                drm_device
                    .claim_plane(plane.handle, *crtc)
                    .map(|claim| (plane, claim))
            }) {
                builder.add_plane(cursor_plane.handle, cursor_claim);
            }
        }

        Ok(builder)
    }

    fn new_active_lease(&mut self, node: DrmNode, lease: DrmLease) {
        if let Backend::Tty(ref mut tty) = self.backend
            && let Some(dev) = tty.devices.get_mut(&node)
        {
            tracing::info!(?node, lease_id = lease.id(), "Activated VR/HMD DRM lease");
            dev.active_leases.push(lease);
        }
    }

    fn lease_destroyed(&mut self, node: DrmNode, lease_id: u32) {
        if let Backend::Tty(ref mut tty) = self.backend
            && let Some(dev) = tty.devices.get_mut(&node)
        {
            dev.active_leases.retain(|lease| lease.id() != lease_id);
            tracing::info!(?node, lease_id, "Revoked/destroyed VR/HMD DRM lease");
        }
    }
}

impl ExtBackgroundEffectHandler for State {
    fn capabilities(&self) -> BackgroundCapability {
        BackgroundCapability::Blur
    }

    fn set_blur_region(&mut self, _wl_surface: WlSurface, _region: RegionAttributes) {
        // Double-buffered in `BackgroundEffectSurfaceCachedState`; applied on `wl_surface.commit`.
    }

    fn unset_blur_region(&mut self, _wl_surface: WlSurface) {
        // Double-buffered in `BackgroundEffectSurfaceCachedState`; applied on `wl_surface.commit`.
    }
}

/// Evaluates double-buffered `ext_background_effect_surface_v1` blur region rects clamped to `bounds`.
/// Returns `None` when the client has not set a blur region, or `Some(rects)` when set (`rects` may
/// be empty if the client passed an empty `wl_region` to explicitly request 0 blurred area).
#[must_use]
pub fn resolve_surface_blur_region(
    surface: &WlSurface,
    bounds: Rectangle<i32, Logical>,
) -> Option<SmallVec<[Rectangle<i32, Logical>; 8]>> {
    with_states(surface, |states| {
        let mut guard = states
            .cached_state
            .get::<BackgroundEffectSurfaceCachedState>();
        let region = guard.current().blur_region.as_ref()?;
        Some(evaluate_blur_region_rects(region, bounds))
    })
}

/// Flattens a `RegionAttributes` (`Add` / `Subtract` ops) into disjoint/bounded logical rectangles.
#[must_use]
pub fn evaluate_blur_region_rects(
    region: &RegionAttributes,
    bounds: Rectangle<i32, Logical>,
) -> SmallVec<[Rectangle<i32, Logical>; 8]> {
    if bounds.size.w <= 0 || bounds.size.h <= 0 {
        return SmallVec::new();
    }
    let mut rects: Vec<Rectangle<i32, Logical>> = Vec::new();
    for &(kind, rect) in &region.rects {
        match kind {
            RectangleKind::Add => {
                if let Some(clipped) = rect.intersection(bounds)
                    && clipped.size.w > 0
                    && clipped.size.h > 0
                {
                    rects.push(clipped);
                }
            }
            RectangleKind::Subtract => {
                if !rects.is_empty() && rect.size.w > 0 && rect.size.h > 0 {
                    rects = Rectangle::subtract_rects_many_in_place(rects, [rect]);
                }
            }
        }
    }
    rects.retain(|r| r.size.w > 0 && r.size.h > 0);
    SmallVec::from_vec(rects)
}

#[cfg(test)]
mod tests {
    use smithay::{
        utils::Rectangle,
        wayland::compositor::{RectangleKind, RegionAttributes},
    };

    use super::evaluate_blur_region_rects;

    #[test]
    fn background_effect_region_evaluates_add_subtract_and_bounds() {
        let region = RegionAttributes {
            rects: vec![
                (
                    RectangleKind::Add,
                    Rectangle::new((0, 0).into(), (400, 300).into()),
                ),
                (
                    RectangleKind::Subtract,
                    Rectangle::new((100, 50).into(), (200, 100).into()),
                ),
            ],
        };
        let bounds = Rectangle::new((0, 0).into(), (350, 250).into());
        let out = evaluate_blur_region_rects(&region, bounds);
        assert!(!out.is_empty());
        // Verify subtracted cutout is absent while surrounding edges remain within bounds.
        assert!(out.iter().all(|r| r.loc.x >= 0
            && r.loc.y >= 0
            && r.loc.x + r.size.w <= 350
            && r.loc.y + r.size.h <= 250));
        let hole = Rectangle::new((100, 50).into(), (200, 100).into());
        assert!(out.iter().all(|r| r.intersection(hole).is_none()));
    }
}

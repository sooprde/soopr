use std::{sync::Mutex, time::Duration};

use smithay::{
    backend::renderer::{
        BufferType, ContextId, ImportMemWl, Renderer, Texture, buffer_dimensions, buffer_has_alpha,
        element::{Id, Kind, texture::TextureRenderElement},
        gles::GlesTexture,
        multigpu::MultiTexture,
        utils::DamageBag,
    },
    desktop::{LayerSurface as DesktopLayerSurface, WindowSurfaceType, layer_map_for_output},
    output::Output,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::{
            Resource,
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
        },
    },
    utils::{Buffer as BufferCoord, IsAlive, Logical, Physical, Point, Rectangle, Size, Transform},
    wayland::{
        compositor::{self, BufferAssignment, SurfaceAttributes, add_destruction_hook},
        shell::{
            wlr_layer::{
                KeyboardInteractivity, Layer as WlrLayer, LayerSurface as WlrLayerSurface,
                LayerSurfaceConfigure, WlrLayerShellHandler, WlrLayerShellState,
            },
            xdg::PopupSurface,
        },
        viewporter::{self, ViewportCachedState},
    },
};
use soopr_core::{
    geometry::LogicalRect,
    id::OutputId,
    layout::{LayoutOp, WindowPlacement},
};

use crate::{
    backend::Backend,
    input::KeyboardFocusTarget,
    render::blur::{CachedBlurElementIds, OutputBlurState, XrayRebuildPolicy},
    state::State,
};

/// Waybar uses its configured CSS name as the layer-shell namespace.
/// Both managed orientations share the user's Waybar rules.
pub fn panel_namespace(namespace: &str) -> &str {
    match namespace {
        "soopr-left" => "waybar",
        other => other,
    }
}

/// Per-layer-surface tracking record stored in `CoreState::tracked_layers` (keyed by `wl_surface` `ObjectId`).
#[derive(Debug, Clone)]
pub struct TrackedLayerSurface {
    pub desktop_layer: DesktopLayerSurface,
    pub output: Output,
    pub initial_configure_sent: bool,
    pub is_mapped: bool,
    previous_layer: WlrLayer,
    keyboard: KeyboardInteractivity,
    pub blur_ids: CachedBlurElementIds,
    pub center: Option<ControlCenter>,
}

/// SwayNC keeps a full-width transparent input surface for outside clicks.
/// Resolve its painted subrectangle when it maps, including after a reload.
#[derive(Debug, Clone, Copy)]
pub struct ControlCenter {
    width: i32,
    right: Option<i32>,
    bottom: i32,
    height: i32,
}

impl ControlCenter {
    fn load() -> Option<Self> {
        let path = soopr_config::default_xdg_config_root().join("swaync/config.json");
        let data = std::fs::read(path).ok()?;
        Self::parse(&data)
    }

    fn parse(data: &[u8]) -> Option<Self> {
        let config: serde_json::Value = serde_json::from_slice(data).ok()?;
        if !config.get("layer-shell-cover-screen")?.as_bool()? {
            return None;
        }
        let pixels = |key: &str| i32::try_from(config.get(key)?.as_u64()?).ok();
        let right = match (
            config.get("control-center-positionX")?.as_str()?,
            config.get("control-center-positionY")?.as_str()?,
        ) {
            ("right", "top") if pixels("control-center-margin-top")? == 0 => {
                Some(pixels("control-center-margin-right")?)
            }
            ("left", "bottom") if pixels("control-center-margin-left")? == 0 => None,
            _ => return None,
        };
        Some(Self {
            width: pixels("control-center-width")?,
            right,
            bottom: pixels("control-center-margin-bottom").unwrap_or(0),
            height: pixels("control-center-height")
                .filter(|h| *h > 0)
                .unwrap_or(i32::MAX),
        })
    }

    pub fn panel(self, size: Size<i32, Logical>) -> Option<Rectangle<i32, Logical>> {
        if self.width <= 0 {
            return None;
        }
        // Cover-screen surfaces include the transparent outside-click region.
        // Crop both orientations to the painted card, excluding its margin.
        let bottom = size.h.saturating_sub(self.bottom);
        if bottom <= 0 {
            return None;
        }
        let height = self.height.min(bottom);
        if let Some(right) = self.right {
            let x = size.w.checked_sub(self.width)?.checked_sub(right)?;
            return (x >= 0).then(|| Rectangle::new((x, 0).into(), (self.width, height).into()));
        }
        Some(Rectangle::new(
            (0, bottom - height).into(),
            (self.width.min(size.w), height).into(),
        ))
    }
}

/// Fast-path GPU-uploaded texture for `Layer::Background` `wl_shm` surfaces (`awww` optimization,
/// `01_ARCHITECTURE.md` §4.3 item 2). Uploading immediately to VRAM and calling
/// `wl_buffer.release()` allows `awww-daemon` to `munmap` its `~19 MB` shared memory pool down to `< 3.5 MiB` RSS.
pub struct FastShmLayerTexture<T: smithay::backend::renderer::Texture> {
    pub element_id: Id,
    pub context_id: ContextId<T>,
    pub texture: T,
    pub buffer_dims: Size<i32, BufferCoord>,
    pub buffer_scale: i32,
    pub buffer_transform: Transform,
    pub src_logical: Option<Rectangle<f64, Logical>>,
    pub dst_logical: Size<i32, Logical>,
    pub is_opaque: bool,
    pub damage_bag: DamageBag<i32, BufferCoord>,
}

#[derive(Default)]
struct FastShmHookRegistered {
    installed: bool,
}

type FastShmUserData<T> = Mutex<Option<FastShmLayerTexture<T>>>;

fn wallpaper_changed(layer: WlrLayer, transitioned: bool, damaged: bool) -> bool {
    layer == WlrLayer::Background && (transitioned || damaged)
}

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.core.protocols.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<WlOutput>,
        layer: WlrLayer,
        namespace: String,
    ) {
        let resolved_output = wl_output
            .as_ref()
            .and_then(Output::from_resource)
            .filter(|out| self.core.outputs.values().any(|rt| rt.output == *out))
            .or_else(|| {
                self.core
                    .layout
                    .focused_output
                    .and_then(|oid| self.core.outputs.get(oid))
                    .map(|rt| rt.output.clone())
            })
            .or_else(|| {
                self.core
                    .outputs
                    .values()
                    .next()
                    .map(|rt| rt.output.clone())
            });

        let Some(output) = resolved_output else {
            // 0-output headless state: gracefully close layer surface rather than panicking.
            surface.send_close();
            return;
        };

        let surf_id = surface.wl_surface().id();
        let out_name = output.name();
        let desktop_layer = DesktopLayerSurface::new(surface, namespace.clone());

        self.core.tracked_layers.insert(
            surf_id,
            TrackedLayerSurface {
                center: None,
                desktop_layer,
                output,
                initial_configure_sent: false,
                is_mapped: false,
                previous_layer: layer,
                keyboard: KeyboardInteractivity::None,
                blur_ids: CachedBlurElementIds::default(),
            },
        );

        tracing::debug!(
            namespace = %namespace,
            ?layer,
            output = %out_name,
            "Registered new wlr_layer_shell_v1 surface"
        );
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: PopupSurface) {
        // XdgShellHandler already tracked the parentless popup. Smithay
        // attaches it on commit after get_popup assigns the layer parent.
        // Registering it again draws both the tooltip and its fillets twice.
        self.unconstrain_popup(&popup);
    }

    fn ack_configure(&mut self, surface: WlSurface, configure: LayerSurfaceConfigure) {
        tracing::trace!(
            surface = ?surface.id(),
            serial = ?configure.serial,
            size = ?configure.state.size,
            "Client acknowledged zwlr_layer_surface_v1 configure"
        );
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let surf_id = surface.wl_surface().id();
        let Some(tracked) = self.core.tracked_layers.remove(&surf_id) else {
            return;
        };

        if self.core.focused_on_demand_layer.as_ref() == Some(&tracked.desktop_layer) {
            self.core.focused_on_demand_layer = None;
        }

        let non_excl_zone = {
            let mut map = layer_map_for_output(&tracked.output);
            map.unmap_layer(&tracked.desktop_layer);
            map.cleanup();
            let zone = map.non_exclusive_zone();
            // Architectural Invariant #3: Explicitly drop `LayerMap` MutexGuard before layout/focus callbacks!
            drop(map);
            zone
        };

        self.core.popups.cleanup();
        if tracked.previous_layer == WlrLayer::Background {
            self.notify_background_layer_changed(&tracked.output);
        }
        self.sync_output_exclusive_zone(&tracked.output, non_excl_zone);
        self.sync_layout_and_focus();
    }
}

impl State {
    /// Marks `output`'s Xray wallpaper blur cache dirty and arms a single non-stacking `34 ms`
    /// coalesce timer when animated wallpaper throttling (`throttle-30fps`) skips an intermediate frame.
    pub fn notify_background_layer_changed(&mut self, output: &Output) {
        self.core.clock.sync_live();
        let now = self.core.clock.now();
        let policy_str = self
            .core
            .config
            .decoration
            .blur
            .xray_animated_policy
            .clone();

        let mut matched_oid = None;
        let mut need_timer = false;
        for (oid, out_rt) in &mut self.core.outputs {
            if out_rt.output == *output {
                matched_oid = Some(oid);
                out_rt.blur_state.on_background_commit(now);
                if matches!(
                    out_rt.blur_state.detector.evaluate_policy(now, &policy_str),
                    XrayRebuildPolicy::SkipThrottled
                ) && !out_rt.xray_throttle_timer_armed
                {
                    out_rt.xray_throttle_timer_armed = true;
                    need_timer = true;
                }
                break;
            }
        }

        let Some(out_id) = matched_oid else { return };
        self.schedule_output_redraw(out_id);
        if need_timer {
            let _ = self.core.loop_handle.insert_source(
                Timer::from_duration(Duration::from_millis(34)),
                move |_, (), state| {
                    let should_redraw = if let Some(rt) = state.core.outputs.get_mut(out_id) {
                        rt.xray_throttle_timer_armed = false;
                        rt.blur_state.xray_dirty
                    } else {
                        false
                    };
                    if should_redraw {
                        state.schedule_output_redraw(out_id);
                    }
                    TimeoutAction::Drop
                },
            );
        }
    }
    /// Intercepts `wl_shm` commits on `Layer::Background` surfaces (`awww-daemon`), immediately
    /// uploading pixel data into VRAM and firing `wl_buffer.release()` on the spot
    /// so `awww` releases its `~19 MB` shared memory pool immediately (`01_ARCHITECTURE.md` §4.3).
    pub fn preprocess_background_layer_shm_commit(&mut self, surface: &WlSurface) {
        let Some(tracked) = self.core.tracked_layers.get(&surface.id()) else {
            return;
        };
        if tracked.desktop_layer.layer() != WlrLayer::Background {
            // If the client dynamically moved out of `Layer::Background`, drop any cached SHM texture.
            clear_fast_shm_texture(surface);
            return;
        }

        let mut should_install_hook = false;

        match &mut self.backend {
            Backend::Winit(winit_backend) => {
                should_install_hook =
                    preprocess_shm_with_renderer(winit_backend.graphics.renderer(), surface);
            }
            Backend::Tty(tty_backend) => {
                if tty_backend.session_active
                    && !tty_backend.is_suspending
                    && tty_backend.any_output_awake
                    && let Ok(mut renderer) =
                        tty_backend.gpus.single_renderer(&tty_backend.render_gpu)
                {
                    should_install_hook = preprocess_shm_with_renderer(&mut renderer, surface);
                } else if compositor::with_states(surface, |states| {
                    states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer
                        .is_some()
                }) {
                    // Let the standard renderer pick up the new attachment on resume.
                    clear_fast_shm_texture(surface);
                }
            }
            #[cfg(test)]
            Backend::Headless => {}
        }

        if should_install_hook {
            add_destruction_hook(surface, |_: &mut Self, surf| {
                clear_fast_shm_texture(surf);
            });
        }
    }

    /// Processes `wl_surface.commit` for a tracked `wlr-layer-shell-v1` surface.
    pub fn handle_layer_surface_commit(&mut self, surface: &WlSurface, content_changed: bool) {
        let Some((desktop_layer, output, initial_configure_sent, was_mapped)) =
            self.core.tracked_layers.get(&surface.id()).map(|t| {
                (
                    t.desktop_layer.clone(),
                    t.output.clone(),
                    t.initial_configure_sent,
                    t.is_mapped,
                )
            })
        else {
            return;
        };

        let cached = desktop_layer.cached_state();

        if !initial_configure_sent {
            let non_excl_zone = {
                let mut map = layer_map_for_output(&output);
                let _ = map.map_layer(&desktop_layer);
                let zone = map.non_exclusive_zone();
                // Architectural Invariant #3: Explicitly drop `LayerMap` before `send_configure`!
                drop(map);
                zone
            };

            if let Some(tracked) = self.core.tracked_layers.get_mut(&surface.id()) {
                tracked.initial_configure_sent = true;
            }
            desktop_layer.layer_surface().send_configure();
            self.sync_output_exclusive_zone(&output, non_excl_zone);
            return;
        }

        let is_now_mapped =
            cached.last_acked.is_some() && surface_has_standard_or_fast_buffer(surface);
        let newly_mapped = !was_mapped && is_now_mapped;
        let newly_unmapped = was_mapped && !is_now_mapped;
        if newly_mapped
            && (desktop_layer.namespace() == "soopr-launcher"
                || crate::protocols::xdg::is_search_panel(desktop_layer.namespace()))
        {
            self.dismiss_preview();
        }

        if newly_mapped
            && (desktop_layer.layer() == WlrLayer::Background
                || matches!(
                    panel_namespace(desktop_layer.namespace()),
                    "waybar" | "soopr-greeter"
                ))
        {
            tracing::info!(mono_us = crate::monotonic_us(), namespace = desktop_layer.namespace(),
                output = %output.name(), "Session layer mapped");
        }
        let mut layer_changed = false;
        let mut left_background = false;
        let mut keyboard_changed = false;
        if let Some(tracked) = self.core.tracked_layers.get_mut(&surface.id()) {
            left_background = tracked.previous_layer == WlrLayer::Background
                && desktop_layer.layer() != WlrLayer::Background;
            layer_changed = tracked.previous_layer != desktop_layer.layer();
            keyboard_changed = tracked.keyboard != cached.keyboard_interactivity;
            tracked.previous_layer = desktop_layer.layer();
            tracked.keyboard = cached.keyboard_interactivity;
            tracked.is_mapped = is_now_mapped;
            if newly_mapped && desktop_layer.namespace() == "swaync-control-center" {
                tracked.center = ControlCenter::load();
            }
            if newly_unmapped {
                tracked.initial_configure_sent = false;
            }
        }

        if newly_mapped && desktop_layer.namespace() == "swaync-control-center" {
            self.core.clear_retracting_panels();
        }

        let (non_excl_zone, zone_changed, moved) = {
            let mut map = layer_map_for_output(&output);
            let old_zone = map.non_exclusive_zone();
            let old_geometry = map.layer_geometry(&desktop_layer);
            if newly_unmapped {
                map.unmap_layer(&desktop_layer);
            } else {
                let _ = map.map_layer(&desktop_layer);
                map.arrange();
            }
            let zone = map.non_exclusive_zone();
            // Architectural Invariant #3: Explicitly drop `LayerMap` guard!
            let moved = old_geometry != map.layer_geometry(&desktop_layer);
            drop(map);
            (zone, old_zone != zone, moved)
        };

        if newly_unmapped {
            if self.core.focused_on_demand_layer.as_ref() == Some(&desktop_layer) {
                self.core.focused_on_demand_layer = None;
            }
            if !desktop_layer.layer_surface().has_pending_changes() {
                // Ready for re-initial configure if client maps again later.
            }
        } else if newly_mapped
            && cached.keyboard_interactivity == KeyboardInteractivity::OnDemand
            && self.is_layer_eligible_for_on_demand_focus(&desktop_layer)
        {
            // Contract (`02_WM_SPEC.md` §3.2 & M3a): Auto-focus `OnDemand` surface when newly mapped!
            self.core.focused_on_demand_layer = Some(desktop_layer.clone());
        }

        let layout_changed =
            newly_mapped || newly_unmapped || layer_changed || keyboard_changed || zone_changed;
        if left_background
            || wallpaper_changed(
                desktop_layer.layer(),
                layer_changed,
                content_changed || moved || newly_mapped || newly_unmapped,
            )
        {
            self.notify_background_layer_changed(&output);
        } else if let Some(id) = self
            .core
            .outputs
            .iter()
            .find_map(|(id, rt)| (rt.output == output).then_some(id))
        {
            self.schedule_output_redraw(id);
        }

        // For a clock tick, the surface's damage history is sufficient. Do
        // not reflow workspaces or restart animation tracks on other outputs.
        if layout_changed || !self.core.config.performance.strict_damage_tracking {
            self.sync_output_exclusive_zone(&output, non_excl_zone);
            self.sync_layout_and_focus();
        }
    }

    /// Returns `true` when `layer` is allowed to claim `OnDemand` keyboard focus under `02_WM_SPEC.md` §3.2.
    #[must_use]
    pub fn is_layer_eligible_for_on_demand_focus(&self, layer: &DesktopLayerSurface) -> bool {
        match layer.layer() {
            WlrLayer::Overlay | WlrLayer::Top => true,
            WlrLayer::Bottom | WlrLayer::Background => self.active_workspace_is_empty(),
        }
    }

    /// Evaluates the strict M3a/M5b keyboard focus priority hierarchy (`02_WM_SPEC.md` §3.2):
    /// `SessionLock` > `Overlay+Exclusive` > `Top+Exclusive` > `Overlay/Top+OnDemand` >
    /// `Active Window` > `Bottom/Background` (when empty).
    pub fn resolve_desired_keyboard_focus(
        &mut self,
        window_focus: Option<soopr_core::id::WindowId>,
    ) -> Option<KeyboardFocusTarget> {
        // Priority 1 (`02_WM_SPEC.md` §3.2): Active `ext-session-lock-v1` strictly isolates keyboard
        // focus to `LockSurface` (or `None` on fail-closed crash blackout).
        if self.is_session_locked() {
            return self
                .resolve_locked_keyboard_focus()
                .map(KeyboardFocusTarget::Lock);
        }

        // 1. Validate `focused_on_demand_layer` is still alive, mapped, and still requesting `OnDemand`.
        if let Some(ref on_demand) = self.core.focused_on_demand_layer {
            let valid = on_demand.alive()
                && surface_has_standard_or_fast_buffer(on_demand.wl_surface())
                && on_demand.cached_state().keyboard_interactivity
                    == KeyboardInteractivity::OnDemand
                && self.is_layer_eligible_for_on_demand_focus(on_demand);
            if !valid {
                self.core.focused_on_demand_layer = None;
            }
        }

        // Ordered output search: focused output first, then remaining outputs.
        let mut ordered_outputs: Vec<Output> = Vec::with_capacity(self.core.outputs.len());
        if let Some(foc_id) = self.core.layout.focused_output
            && let Some(rt) = self.core.outputs.get(foc_id)
        {
            ordered_outputs.push(rt.output.clone());
        }
        for (_, rt) in &self.core.outputs {
            if !ordered_outputs.contains(&rt.output) {
                ordered_outputs.push(rt.output.clone());
            }
        }

        // Priority 3 (`02_WM_SPEC.md` §3.2): `Layer::Overlay` with `KeyboardInteractivity::Exclusive` (e.g., Fuzzel/Rofi).
        if let Some(excl_overlay) = find_exclusive_layer_on(&ordered_outputs, WlrLayer::Overlay) {
            return Some(KeyboardFocusTarget::Layer(excl_overlay));
        }

        // Priority 4 (`02_WM_SPEC.md` §3.2): `Layer::Top` with `KeyboardInteractivity::Exclusive`
        // (Strictly beats `OnDemand` even on `Overlay` or `Top` — `Exclusive > OnDemand`!).
        if let Some(excl_top) = find_exclusive_layer_on(&ordered_outputs, WlrLayer::Top) {
            return Some(KeyboardFocusTarget::Layer(excl_top));
        }

        // Priority 5 (`02_WM_SPEC.md` §3.2): `Layer::Overlay` or `Layer::Top` with `OnDemand` when active.
        if let Some(ref on_demand) = self.core.focused_on_demand_layer
            && matches!(on_demand.layer(), WlrLayer::Overlay | WlrLayer::Top)
        {
            // `Layer::Top` `OnDemand` yields only if the active workspace has a `Fullscreen` window covering `Top`.
            let occluded_by_fullscreen = on_demand.layer() == WlrLayer::Top
                && window_focus.is_some_and(|wid| {
                    matches!(
                        self.core.layout.window_placement(&wid),
                        Some(WindowPlacement::Fullscreen { .. })
                    )
                });
            if !occluded_by_fullscreen {
                return Some(KeyboardFocusTarget::Layer(on_demand.clone()));
            }
        }

        // Priority 6 (`02_WM_SPEC.md` §3.2): Active workspace window (`Fullscreen` > `Floating` > `Tiled`).
        if let Some(win_id) = window_focus
            && let Some(win) = self.core.windows.get(win_id)
            && win.is_mapped
            && win.toplevel.alive()
        {
            return Some(KeyboardFocusTarget::Toplevel(win.toplevel.clone()));
        }

        // Priority 7 (`02_WM_SPEC.md` §3.2): `Layer::Bottom` & `Layer::Background` ONLY when active workspace is empty.
        if self.active_workspace_is_empty() {
            if let Some(excl_bot) = find_exclusive_layer_on(&ordered_outputs, WlrLayer::Bottom) {
                return Some(KeyboardFocusTarget::Layer(excl_bot));
            }
            if let Some(excl_bg) = find_exclusive_layer_on(&ordered_outputs, WlrLayer::Background) {
                return Some(KeyboardFocusTarget::Layer(excl_bg));
            }
            if let Some(ref on_demand) = self.core.focused_on_demand_layer {
                return Some(KeyboardFocusTarget::Layer(on_demand.clone()));
            }
        }

        None
    }

    /// Updates `LayoutOp::UpdateOutputExclusiveZone` for `output` from `LayerMap::non_exclusive_zone()`.
    pub fn sync_output_exclusive_zone(&mut self, output: &Output, zone: Rectangle<i32, Logical>) {
        let Some((out_id, out_loc)) = self.core.outputs.iter().find_map(|(id, rt)| {
            (rt.output == *output).then(|| (id, rt.output.current_location().to_f64()))
        }) else {
            return;
        };

        let non_exclusive_rect = (zone.size.w > 0 && zone.size.h > 0).then(|| {
            LogicalRect::new(
                out_loc.x + f64::from(zone.loc.x),
                out_loc.y + f64::from(zone.loc.y),
                f64::from(zone.size.w),
                f64::from(zone.size.h),
            )
        });

        self.core.layout.apply(LayoutOp::UpdateOutputExclusiveZone {
            id: out_id,
            non_exclusive_rect,
        });
        self.core.ipc.mark_outputs_dirty();
    }

    /// Re-arranges all mapped layer surfaces on `output_id` after an output mode/scale change.
    pub fn rearrange_layers_for_output(&mut self, output_id: OutputId) {
        let Some(rt) = self.core.outputs.get_mut(output_id) else {
            return;
        };
        let output = rt.output.clone();
        rt.damage_tracker =
            smithay::backend::renderer::damage::OutputDamageTracker::from_output(&output);
        let (zone, layers) = {
            let mut map = layer_map_for_output(&output);
            map.cleanup();
            map.arrange();
            (
                map.non_exclusive_zone(),
                map.layers().cloned().collect::<Vec<_>>(),
            )
        };
        finish_layer_resize(&mut rt.blur_state, layers, |layer| {
            layer.layer_surface().send_configure();
        });
        self.sync_output_exclusive_zone(&output, zone);
    }

    /// Deterministically unmaps and closes all `LayerSurface`s on `output` upon disconnect/shutdown
    /// (`01_ARCHITECTURE.md` §4.2 item 1 — prevents `~84 MiB` leak on monitor hotplug).
    pub fn cleanup_layers_for_output(&mut self, output: &Output) {
        let layers_to_close: Vec<DesktopLayerSurface> = {
            let mut map = layer_map_for_output(output);
            let collected: Vec<DesktopLayerSurface> = map.layers().cloned().collect();
            for layer in &collected {
                map.unmap_layer(layer);
            }
            // Architectural Invariant #3: Explicitly drop `LayerMap` before sending `closed()`!
            drop(map);
            collected
        };

        self.core
            .tracked_layers
            .retain(|_, tracked| tracked.output != *output);

        for layer in layers_to_close {
            if self.core.focused_on_demand_layer.as_ref() == Some(&layer) {
                self.core.focused_on_demand_layer = None;
            }
            clear_fast_shm_texture(layer.wl_surface());
            layer.layer_surface().send_close();
        }
    }

    fn active_workspace_is_empty(&self) -> bool {
        if let Some(spec_id) = self.core.layout.active_special_workspace
            && let Some(ws) = self.core.layout.workspaces.get(spec_id)
            && !ws.is_empty()
        {
            return false;
        }
        if let Some(out_id) = self.core.layout.focused_output
            && let Some(mon) = self.core.layout.monitors.get(&out_id)
            && let Some(ws) = self.core.layout.workspaces.get(mon.active_workspace)
        {
            return ws.is_empty();
        }
        true
    }
}

fn find_exclusive_layer_on(outputs: &[Output], level: WlrLayer) -> Option<DesktopLayerSurface> {
    for output in outputs {
        let found = {
            let map = layer_map_for_output(output);
            let res = map
                .layers_on(level)
                .rev()
                .find(|l| {
                    l.alive()
                        && surface_has_standard_or_fast_buffer(l.wl_surface())
                        && l.cached_state().keyboard_interactivity
                            == KeyboardInteractivity::Exclusive
                })
                .cloned();
            drop(map);
            res
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

fn preprocess_shm_with_renderer<R>(renderer: &mut R, surface: &WlSurface) -> bool
where
    R: Renderer + ImportMemWl,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let ctx_id = renderer.context_id();
    let mut should_install_hook = false;

    compositor::with_states(surface, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(|| FastShmUserData::<R::TextureId>::new(None));
        let hook_tracker = states
            .data_map
            .get_or_insert_threadsafe(|| Mutex::new(FastShmHookRegistered::default()));
        if let Ok(mut hg) = hook_tracker.lock()
            && !hg.installed
        {
            hg.installed = true;
            should_install_hook = true;
        }

        let new_shm = {
            let mut attrs_guard = states.cached_state.get::<SurfaceAttributes>();
            let attrs = attrs_guard.current();
            match attrs.buffer.as_ref() {
                Some(BufferAssignment::NewBuffer(buf))
                    if matches!(
                        smithay::backend::renderer::buffer_type(buf),
                        Some(BufferType::Shm)
                    ) =>
                {
                    Some((
                        buf.clone(),
                        attrs.buffer_scale.max(1),
                        attrs.buffer_transform.into(),
                    ))
                }
                _ => None,
            }
        };

        if let Some((wl_buf, buffer_scale, buffer_transform)) = new_shm {
            let Some(dims) = buffer_dimensions(&wl_buf) else {
                if let Some(slot) = states.data_map.get::<FastShmUserData<R::TextureId>>()
                    && let Ok(mut guard) = slot.lock()
                {
                    *guard = None;
                }
                return;
            };

            let is_opaque = !buffer_has_alpha(&wl_buf).unwrap_or(true);
            let surface_size = dims.to_logical(buffer_scale, buffer_transform);
            let (src_logical, dst_logical) = resolve_viewport_geometry(states, surface_size);

            let full_buf_rect = Rectangle::from_size(dims);
            // This path consumes the attachment before Smithay can invalidate its
            // surface texture cache. Import the complete, current-sized buffer.
            match renderer.import_shm_buffer(&wl_buf, None, &[full_buf_rect]) {
                Ok(tex) => {
                    if let Some(slot) = states.data_map.get::<FastShmUserData<R::TextureId>>()
                        && let Ok(mut guard) = slot.lock()
                    {
                        match guard.as_mut() {
                            Some(existing)
                                if existing.context_id == ctx_id
                                    && existing.buffer_dims == dims =>
                            {
                                existing.texture = tex;
                                existing.buffer_scale = buffer_scale;
                                existing.buffer_transform = buffer_transform;
                                existing.src_logical = src_logical;
                                existing.dst_logical = dst_logical;
                                existing.is_opaque = is_opaque;
                                existing.damage_bag.add([full_buf_rect]);
                            }
                            _ => {
                                let mut bag = DamageBag::default();
                                bag.add([full_buf_rect]);
                                *guard = Some(FastShmLayerTexture {
                                    element_id: Id::from_wayland_resource(surface),
                                    context_id: ctx_id,
                                    texture: tex,
                                    buffer_dims: dims,
                                    buffer_scale,
                                    buffer_transform,
                                    src_logical,
                                    dst_logical,
                                    is_opaque,
                                    damage_bag: bag,
                                });
                            }
                        }
                        // Only consume and release a buffer once its replacement is ready.
                        drop(guard);
                        let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                        attrs.current().buffer = None;
                        attrs.current().damage.clear();
                        drop(attrs);
                        wl_buf.release();
                    }
                }
                Err(err) => {
                    if let Some(slot) = states.data_map.get::<FastShmUserData<R::TextureId>>()
                        && let Ok(mut guard) = slot.lock()
                    {
                        *guard = None;
                    }
                    tracing::warn!(error = %err, "Background SHM upload failed, falling back to Smithay");
                }
            }

            return;
        }

        let buffer_state_kind = {
            let mut attrs_guard = states.cached_state.get::<SurfaceAttributes>();
            match attrs_guard.current().buffer.as_ref() {
                Some(BufferAssignment::Removed) | Some(BufferAssignment::NewBuffer(_)) => true,
                None => false,
            }
        };

        if buffer_state_kind {
            if let Some(slot) = states.data_map.get::<FastShmUserData<R::TextureId>>()
                && let Ok(mut guard) = slot.lock()
            {
                *guard = None;
            }
        } else {
            let existing_dims = states
                .data_map
                .get::<FastShmUserData<R::TextureId>>()
                .and_then(|s| s.lock().ok())
                .and_then(|g| {
                    g.as_ref()
                        .map(|f| (f.buffer_dims, f.buffer_scale, f.buffer_transform))
                });

            if let Some((dims, b_scale, b_transform)) = existing_dims {
                let surface_size = dims.to_logical(b_scale, b_transform);
                let (src_logical, dst_logical) = resolve_viewport_geometry(states, surface_size);
                if let Some(slot) = states.data_map.get::<FastShmUserData<R::TextureId>>()
                    && let Ok(mut guard) = slot.lock()
                    && let Some(fast) = guard.as_mut()
                {
                    fast.src_logical = src_logical;
                    fast.dst_logical = dst_logical;
                }
            }
        }
    });

    should_install_hook
}

fn fast_shm_dst_logical(states: &compositor::SurfaceData) -> Option<Size<i32, Logical>> {
    states
        .data_map
        .get::<FastShmUserData<GlesTexture>>()
        .and_then(|s| s.lock().ok())
        .and_then(|g| g.as_ref().map(|f| f.dst_logical))
        .or_else(|| {
            states
                .data_map
                .get::<FastShmUserData<MultiTexture>>()
                .and_then(|s| s.lock().ok())
                .and_then(|g| g.as_ref().map(|f| f.dst_logical))
        })
}

/// Checks whether `surface` currently has either a standard `RendererSurfaceState` view OR an
/// uploaded `FastShmLayerTexture` (`awww` fast-released SHM wallpaper).
#[must_use]
pub fn surface_has_standard_or_fast_buffer(surface: &WlSurface) -> bool {
    let has_standard =
        smithay::backend::renderer::utils::with_renderer_surface_state(surface, |state| {
            state.view().is_some()
        })
        .unwrap_or(false);
    if has_standard {
        return true;
    }
    compositor::with_states(surface, |states| fast_shm_dst_logical(states).is_some())
}

/// Builds a `TextureRenderElement<T>` if `surface` holds an active `FastShmLayerTexture<T>`.
#[must_use]
pub fn render_element_from_fast_shm_layer<T>(
    surface: &WlSurface,
    phys_location: Point<i32, Physical>,
    alpha: f32,
) -> Option<TextureRenderElement<T>>
where
    T: Texture + Clone + Send + 'static,
{
    compositor::with_states(surface, |states| {
        let slot = states.data_map.get::<FastShmUserData<T>>()?;
        let guard = slot.lock().ok()?;
        let fast = guard.as_ref()?;

        let opaque_regions = fast
            .is_opaque
            .then(|| vec![Rectangle::from_size(fast.buffer_dims)]);

        Some(TextureRenderElement::from_texture_with_damage(
            fast.element_id.clone(),
            fast.context_id.clone(),
            phys_location.to_f64(),
            fast.texture.clone(),
            fast.buffer_scale,
            fast.buffer_transform,
            Some(alpha),
            // While a resize configure is outstanding, sample only the committed buffer.
            Some(fast.src_logical.unwrap_or_else(|| {
                Rectangle::from_size(
                    fast.buffer_dims
                        .to_logical(fast.buffer_scale, fast.buffer_transform)
                        .to_f64(),
                )
            })),
            Some(fast.dst_logical),
            opaque_regions,
            fast.damage_bag.snapshot(),
            Kind::Unspecified,
        ))
    })
}

/// Returns the output-local logical origin `(x, y)` of a mapped `DesktopLayerSurface` inside `output`.
#[must_use]
pub fn layer_local_origin(output: &Output, layer: &DesktopLayerSurface) -> Point<i32, Logical> {
    let map = layer_map_for_output(output);
    let loc = map
        .layer_geometry(layer)
        .map(|g| g.loc - layer.geometry().loc)
        .unwrap_or_default();
    // Architectural Invariant #3: Drop `LayerMap` guard promptly!
    drop(map);
    loc
}

/// Returns the logical `(x, y, width, height)` of a mapped `DesktopLayerSurface` strictly from its
/// main surface state (`LayerMap` location + main surface view/configured size, NEVER subsurfaces!).
#[must_use]
pub fn main_layer_surface_logical_rect(
    output: &Output,
    layer: &DesktopLayerSurface,
) -> LogicalRect {
    let out_loc = output.current_location().to_f64();
    let local_loc = layer_local_origin(output, layer);

    let main_size = compositor::with_states(layer.wl_surface(), fast_shm_dst_logical)
        .or_else(|| {
            let geo = layer.geometry();
            (geo.size.w > 0 && geo.size.h > 0).then_some(geo.size)
        })
        .unwrap_or_else(|| {
            let cached = layer.cached_state();
            cached
                .last_acked
                .and_then(|c| c.state.size)
                .unwrap_or(cached.size)
        });

    LogicalRect::new(
        out_loc.x + f64::from(local_loc.x),
        out_loc.y + f64::from(local_loc.y),
        f64::from(main_size.w.max(0)),
        f64::from(main_size.h.max(0)),
    )
}

/// Hit-tests a `DesktopLayerSurface` (popups first, then main surface + subsurfaces), returning
/// `(hit_wl_surface, hit_surface_global_logical_origin)` ready for `PointerHandle::motion`.
#[must_use]
pub fn hit_test_desktop_layer(
    output: &Output,
    layer: &DesktopLayerSurface,
    local_loc: Point<i32, Logical>,
    global_pos: Point<f64, Logical>,
) -> Option<(WlSurface, Point<f64, Logical>)> {
    let out_loc = output.current_location().to_f64();
    let layer_origin_global = out_loc + local_loc.to_f64();
    let rel_point = global_pos - layer_origin_global;

    if let Some((surf, surf_rel)) = layer.surface_under(rel_point, WindowSurfaceType::ALL) {
        return Some((surf, layer_origin_global + surf_rel.to_f64()));
    }

    // Fallback hit-test for `FastShmLayerTexture` background surfaces (where `RendererSurfaceState.view` is `None`).
    let hit_fast = compositor::with_states(layer.wl_surface(), |states| {
        let dst = fast_shm_dst_logical(states)?;
        let bounds = Rectangle::<f64, Logical>::from_size(dst.to_f64());
        if !bounds.contains(rel_point) {
            return None;
        }
        let mut attrs_guard = states.cached_state.get::<SurfaceAttributes>();
        let allowed = match attrs_guard.current().input_region.as_ref() {
            Some(region) => region.contains(rel_point.to_i32_floor()),
            None => true,
        };
        allowed.then_some(())
    });

    hit_fast.map(|()| (layer.wl_surface().clone(), layer_origin_global))
}

fn clear_fast_shm_texture(surface: &WlSurface) {
    compositor::with_states(surface, |states| {
        if let Some(slot) = states.data_map.get::<FastShmUserData<GlesTexture>>()
            && let Ok(mut guard) = slot.lock()
        {
            *guard = None;
        }
        if let Some(slot) = states.data_map.get::<FastShmUserData<MultiTexture>>()
            && let Ok(mut guard) = slot.lock()
        {
            *guard = None;
        }
    });
}

fn resolve_viewport_geometry(
    states: &compositor::SurfaceData,
    surface_size: Size<i32, Logical>,
) -> (Option<Rectangle<f64, Logical>>, Size<i32, Logical>) {
    viewporter::ensure_viewport_valid(states, surface_size);
    let mut vp_guard = states.cached_state.get::<ViewportCachedState>();
    let vp = vp_guard.current();
    let src = vp.src;
    let dst = vp.size().unwrap_or(surface_size);
    (src, Size::from((dst.w.max(1), dst.h.max(1))))
}

fn finish_layer_resize<T>(
    blur: &mut OutputBlurState,
    layers: impl IntoIterator<Item = T>,
    configure: impl FnMut(T),
) {
    blur.on_output_resize();
    layers.into_iter().for_each(configure);
}

#[cfg(test)]
mod tests {
    use super::{Duration, OutputBlurState, finish_layer_resize};

    #[test]
    fn named_rail_uses_the_same_layer_rules_as_the_top_bar() {
        assert_eq!(super::panel_namespace("soopr-left"), "waybar");
        assert_eq!(super::panel_namespace("waybar"), "waybar");
        assert_eq!(super::panel_namespace("soopr-launcher"), "soopr-launcher");
    }

    #[test]
    fn control_center_uses_painted_width_inside_click_catcher() -> Result<(), String> {
        let config = include_bytes!("../../../../defaults/swaync/config.json");
        let panel = super::ControlCenter::parse(config).ok_or("invalid control center")?;
        let rect = panel.panel((1280, 720).into()).ok_or("missing panel")?;
        assert_eq!(rect.loc.x, 904);
        assert_eq!(rect.size, (340, 600).into());
        assert_eq!(panel.panel((1280, 480).into()).map(|r| r.size.h), Some(472));
        assert_eq!(panel.panel((340, 600).into()), None);
        let left = super::ControlCenter::parse(br#"{"layer-shell-cover-screen":true,"control-center-positionX":"left","control-center-positionY":"bottom","control-center-margin-left":0,"control-center-margin-bottom":36,"control-center-width":340,"control-center-height":420}"#).ok_or("missing rail")?;
        let rect = left.panel((1236, 720).into()).ok_or("missing panel")?;
        assert_eq!(rect.loc, (0, 264).into());
        assert_eq!(rect.size, (340, 420).into());
        assert_eq!(rect.loc.y + rect.size.h, 720 - 36);
        Ok(())
    }

    #[test]
    fn bar_damage_and_empty_commits_do_not_invalidate_wallpaper() {
        use super::{WlrLayer, wallpaper_changed};
        for layer in [WlrLayer::Top, WlrLayer::Bottom, WlrLayer::Overlay] {
            assert!(!wallpaper_changed(layer, false, true));
        }
        assert!(!wallpaper_changed(WlrLayer::Background, false, false));
        assert!(wallpaper_changed(WlrLayer::Background, false, true));
    }

    #[test]
    fn background_commit_and_resize_force_damage_and_reconfigure_layers() {
        let mut blur = OutputBlurState::default();
        blur.on_background_commit(Duration::ZERO);
        assert!(blur.xray_dirty && blur.full_damage_pending);

        blur.full_damage_pending = false;
        blur.xray_dirty = false;
        blur.xray_has_valid_cache = true;
        let mut configured = Vec::new();
        let layers = ["awww", "waybar", "swaync"];
        finish_layer_resize(&mut blur, layers, |layer| configured.push(layer));
        assert_eq!(configured, layers);
        assert!(blur.full_damage_pending && blur.xray_dirty && !blur.xray_has_valid_cache);
    }
}

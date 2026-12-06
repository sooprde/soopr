use std::{sync::Mutex, time::Duration};

use smallvec::SmallVec;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            ImportAll, ImportMem, Renderer, Texture,
            element::{
                Kind, RenderElementStates, default_primary_scanout_output_compare,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                solid::{SolidColorBuffer, SolidColorRenderElement},
                surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
                texture::TextureRenderElement,
            },
            gles::GlesRenderer,
        },
    },
    desktop::{
        LayerSurface as DesktopLayerSurface, PopupManager, layer_map_for_output,
        utils::{
            OutputPresentationFeedback, send_dmabuf_feedback_surface_tree,
            send_frames_surface_tree, surface_presentation_feedback_flags_from_states,
            surface_primary_scanout_output, take_presentation_feedback_surface_tree,
            update_surface_primary_scanout_output, with_surfaces_surface_tree,
        },
    },
    input::pointer::{CursorImageAttributes, CursorImageStatus},
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{Client, Resource, protocol::wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Monotonic, Physical, Point, Scale, Size, Time, Transform},
    wayland::{
        commit_timing::{CommitTimerBarrierStateUserData, Timestamp},
        compositor::{self, CompositorHandler, SurfaceAttributes},
        dmabuf::DmabufFeedback,
        fifo::FifoBarrierCachedState,
        fractional_scale,
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer as WlrLayer},
            xdg::SurfaceCachedState,
        },
    },
};
use soopr_core::{
    geometry::{OutputScale, snap_border_width},
    id::{OutputId, WindowId},
    layout::{PositionedWindow, WindowPlacement},
};

use crate::{
    protocols::layer::{render_element_from_fast_shm_layer, surface_has_standard_or_fast_buffer},
    state::{CoreState, OutputRuntime, State},
};

smithay::backend::renderer::element::render_elements! {
    pub SooprRenderElement<R> where R: ImportAll + ImportMem;
    Surface = WaylandSurfaceRenderElement<R>,
    Texture = TextureRenderElement<R::TextureId>,
    Memory = MemoryRenderBufferRenderElement<R>,
    Solid = SolidColorRenderElement,
}

impl<R: Renderer> std::fmt::Debug for SooprRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Surface(el) => f.debug_tuple("Surface").field(el).finish(),
            Self::Texture(el) => f.debug_tuple("Texture").field(el).finish(),
            Self::Memory(el) => f.debug_tuple("Memory").field(el).finish(),
            Self::Solid(el) => f.debug_tuple("Solid").field(el).finish(),
            Self::_GenericCatcher(el) => f.debug_tuple("_GenericCatcher").field(el).finish(),
        }
    }
}

/// Per-output `linux-dmabuf` feedback pair separating general GLES sampling from primary-plane scanout.
#[derive(Debug, Clone)]
pub struct SurfaceDmabufFeedback {
    pub render_feedback: DmabufFeedback,
    pub scanout_feedback: DmabufFeedback,
}

/// Summary of fullscreen direct-scanout & VRR eligibility observed while building an output scene.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectScanoutSceneState {
    pub fullscreen_window: Option<WindowId>,
    pub fullscreen_is_focused: bool,
    pub rule_vrr_override: Option<bool>,
    pub scanout_eligible: bool,
}

/// Signals expired `wp-commit-timing-v1` barriers on all surfaces mapped on `output_id` ahead of
/// repaint, strictly dropping `LayerMap` and `SurfaceData` guards before calling `blocker_cleared`
/// (`Architectural Invariant #3`).
pub fn pre_repaint_output(state: &mut State, output_id: OutputId, frame_target: Time<Monotonic>) {
    let deadline = Timestamp::from(frame_target);
    let Some(output_handle) = state
        .core
        .outputs
        .get(output_id)
        .map(|rt| rt.output.clone())
    else {
        return;
    };

    let mut root_surfaces: SmallVec<[WlSurface; 32]> = SmallVec::new();

    if let CursorImageStatus::Surface(ref s) = state.core.cursor_status
        && s.alive()
    {
        root_surfaces.push(s.clone());
    }
    if let Some(ref icon) = state.core.dnd_icon
        && icon.alive()
    {
        root_surfaces.push(icon.clone());
    }

    {
        let map = layer_map_for_output(&output_handle);
        for layer in map.layers() {
            if layer.alive() {
                root_surfaces.push(layer.wl_surface().clone());
                for (popup, _) in PopupManager::popups_for_surface(layer.wl_surface()) {
                    if popup.alive() {
                        root_surfaces.push(popup.wl_surface().clone());
                    }
                }
            }
        }
        drop(map);
    }

    for (_, win) in &state.core.windows {
        if win.is_mapped && win.toplevel.alive() {
            let ws_surf = win.toplevel.wl_surface();
            root_surfaces.push(ws_surf.clone());
            for (popup, _) in PopupManager::popups_for_surface(ws_surf) {
                if popup.alive() {
                    root_surfaces.push(popup.wl_surface().clone());
                }
            }
        }
    }

    let mut unblocked_clients: SmallVec<[Client; 16]> = SmallVec::new();
    for root in &root_surfaces {
        with_surfaces_surface_tree(root, |surf, states| {
            let signaled = states
                .data_map
                .get::<CommitTimerBarrierStateUserData>()
                .and_then(|m| m.lock().ok())
                .is_some_and(|mut timer_state| timer_state.signal_until(deadline));
            if signaled && let Some(client) = surf.client() {
                push_unique_client(&mut unblocked_clients, client);
            }
        });
    }

    flush_unblocked_clients(state, unblocked_clients);
}

/// Notifies `CompositorClientState::blocker_cleared` for all clients whose `wp-commit-timing-v1` or
/// `wp-fifo-v1` barriers were released, after all surface/layer locks have been dropped.
pub fn flush_unblocked_clients(state: &mut State, clients: SmallVec<[Client; 16]>) {
    if clients.is_empty() {
        return;
    }
    let dh = state.core.display_handle.clone();
    for client in clients {
        state
            .client_compositor_state(&client)
            .blocker_cleared(state, &dh);
    }
}

fn push_unique_client(list: &mut SmallVec<[Client; 16]>, client: Client) {
    if !list.iter().any(|c| c.id() == client.id()) {
        list.push(client);
    }
}

/// Rebuilds the front-to-back render element list for `output_id` in-place using pre-allocated
/// scratch vectors (`Architectural Invariant #6: Zero Heap Allocation in Render Hot-Path`).
pub fn build_output_render_elements(
    renderer: &mut GlesRenderer,
    core: &mut CoreState,
    output_id: OutputId,
) -> DirectScanoutSceneState {
    // Temporarily move the pre-allocated scratch Vec out of `OutputRuntime` so the generic builder
    // can populate it in-place without reallocating.
    let Some(mut scratch) = core
        .outputs
        .get_mut(output_id)
        .map(|rt| std::mem::take(&mut rt.render_elements_scratch))
    else {
        return DirectScanoutSceneState::default();
    };
    scratch.clear();

    let mut sink = VecElementSink(&mut scratch);
    let scene_state =
        build_output_render_elements_generic(renderer, core, output_id, None, &mut sink);

    if let Some(out_rt) = core.outputs.get_mut(output_id) {
        out_rt.render_elements_scratch = scratch;
    }
    scene_state
}

/// Builds the front-to-back render element list for a bare-metal KMS/TTY output using a stack-backed
/// `SmallVec` (`Architectural Invariant #6`) and an optional hardware cursor `MemoryRenderBuffer`.
pub fn build_tty_output_render_elements<R>(
    renderer: &mut R,
    core: &mut CoreState,
    output_id: OutputId,
    named_cursor_buffer: Option<&MemoryRenderBuffer>,
    out: &mut SmallVec<[SooprRenderElement<R>; 64]>,
) -> DirectScanoutSceneState
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    out.clear();
    let mut sink = SmallVecElementSink(out);
    build_output_render_elements_generic(renderer, core, output_id, named_cursor_buffer, &mut sink)
}

trait ElementSink<E> {
    fn len(&self) -> usize;
    fn push(&mut self, elem: E);
    fn extend(&mut self, iter: impl IntoIterator<Item = E>);
}

struct VecElementSink<'a, E>(&'a mut Vec<E>);

impl<E> ElementSink<E> for VecElementSink<'_, E> {
    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    fn push(&mut self, elem: E) {
        self.0.push(elem);
    }
    #[inline]
    fn extend(&mut self, iter: impl IntoIterator<Item = E>) {
        self.0.extend(iter);
    }
}

struct SmallVecElementSink<'a, E>(&'a mut SmallVec<[E; 64]>);

impl<E> ElementSink<E> for SmallVecElementSink<'_, E> {
    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }
    #[inline]
    fn push(&mut self, elem: E) {
        self.0.push(elem);
    }
    #[inline]
    fn extend(&mut self, iter: impl IntoIterator<Item = E>) {
        self.0.extend(iter);
    }
}

fn build_output_render_elements_generic<R>(
    renderer: &mut R,
    core: &mut CoreState,
    output_id: OutputId,
    named_cursor_buffer: Option<&MemoryRenderBuffer>,
    sink: &mut impl ElementSink<SooprRenderElement<R>>,
) -> DirectScanoutSceneState
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    if let CursorImageStatus::Surface(ref surf) = core.cursor_status
        && !surf.alive()
    {
        core.cursor_status = CursorImageStatus::default_named();
    }
    if let Some(ref icon) = core.dnd_icon
        && !icon.alive()
    {
        core.dnd_icon = None;
    }

    let is_special_open = core.layout.is_special_active_on_output(output_id);
    let dim_special_alpha = core.config.decoration.dim_special;

    let Some(output_handle) = core.outputs.get(output_id).map(|rt| rt.output.clone()) else {
        return DirectScanoutSceneState::default();
    };

    // Snapshot mapped `(DesktopLayerSurface, local_origin)` pairs per layer and immediately drop
    // `LayerMap` guard (`Architectural Invariant #3`).
    let (overlay_layers, top_layers, bottom_layers, background_layers) = {
        let map = layer_map_for_output(&output_handle);
        let collect_level = |lvl: WlrLayer| -> Vec<(DesktopLayerSurface, Point<i32, Logical>)> {
            map.layers_on(lvl)
                .rev()
                .map(|l| {
                    let loc = map
                        .layer_geometry(l)
                        .map(|g| g.loc - l.geometry().loc)
                        .unwrap_or_default();
                    (l.clone(), loc)
                })
                .collect()
        };
        let ov = collect_level(WlrLayer::Overlay);
        let tp = collect_level(WlrLayer::Top);
        let bt = collect_level(WlrLayer::Bottom);
        let bg = collect_level(WlrLayer::Background);
        drop(map);
        (ov, tp, bt, bg)
    };

    let Some(out_rt) = core.outputs.get_mut(output_id) else {
        return DirectScanoutSceneState::default();
    };

    if !out_rt.dpms_on {
        return DirectScanoutSceneState::default();
    }

    core.layout
        .visible_windows_for_output_into(output_id, &mut out_rt.windows_scratch);

    let has_fullscreen = out_rt.windows_scratch.iter().any(|w| {
        !w.is_in_special_workspace && matches!(w.placement, WindowPlacement::Fullscreen { .. })
    });

    let frac_scale = out_rt.output.current_scale().fractional_scale();
    let scale = Scale::from(frac_scale);
    let output_scale = OutputScale::new(frac_scale);
    let output_loc = out_rt.output.current_location().to_f64();
    let pointer_loc = core.pointer.current_location();

    let pointer_on_this_output = core.layout.monitors.get(&output_id).is_some_and(|mon| {
        pointer_loc.x >= mon.logical_rect.x
            && pointer_loc.x < mon.logical_rect.x + mon.logical_rect.width
            && pointer_loc.y >= mon.logical_rect.y
            && pointer_loc.y < mon.logical_rect.y + mon.logical_rect.height
    });

    // 1. Frontmost: Hardware cursor element (`Kind::Cursor` -> KMS hardware cursor plane).
    match &core.cursor_status {
        CursorImageStatus::Surface(cursor_surf) => {
            let hotspot = compositor::with_states(cursor_surf, |states| {
                states
                    .data_map
                    .get::<Mutex<CursorImageAttributes>>()
                    .and_then(|m| m.lock().ok())
                    .map(|attrs| attrs.hotspot)
                    .unwrap_or_default()
            });
            let cursor_phys: Point<i32, Physical> =
                (pointer_loc - hotspot.to_f64() - output_loc).to_physical_precise_round(scale);
            let cursor_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
                renderer,
                cursor_surf,
                cursor_phys,
                scale,
                1.0,
                Kind::Cursor,
            );
            sink.extend(cursor_elems);
        }
        CursorImageStatus::Named(_) if pointer_on_this_output => {
            if let Some(cursor_buf) = named_cursor_buffer {
                let cursor_phys: Point<i32, Physical> =
                    (pointer_loc - output_loc).to_physical_precise_round(scale);
                if let Ok(mem_elem) = MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    cursor_phys.to_f64(),
                    cursor_buf,
                    Some(1.0),
                    None,
                    None,
                    Kind::Cursor,
                ) {
                    sink.push(SooprRenderElement::from(mem_elem));
                }
            }
        }
        CursorImageStatus::Named(_) | CursorImageStatus::Hidden => {}
    }

    // 2. Drag-and-drop icon surface (when active — occludes fullscreen direct scanout).
    let mut non_cursor_occluder_above = false;
    if let Some(ref dnd_surf) = core.dnd_icon {
        let dnd_phys: Point<i32, Physical> =
            (pointer_loc - output_loc).to_physical_precise_round(scale);
        let dnd_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
            renderer,
            dnd_surf,
            dnd_phys,
            scale,
            1.0,
            Kind::Unspecified,
        );
        if !dnd_elems.is_empty() {
            non_cursor_occluder_above = true;
        }
        sink.extend(dnd_elems);
    }

    // 3. `Layer::Overlay` surfaces & popups (always above fullscreen, e.g., Fuzzel/OSD).
    let count_before_top_layers = sink.len();
    push_layer_list_elements(renderer, &overlay_layers, false, scale, sink);

    // 4. `Layer::Top` surfaces & popups (Waybar hides behind fullscreen windows per `02_WM_SPEC.md` §2.4,
    // while `Exclusive` launchers on `Layer::Top` remain visible above fullscreen).
    push_layer_list_elements(renderer, &top_layers, has_fullscreen, scale, sink);
    if sink.len() > count_before_top_layers {
        non_cursor_occluder_above = true;
    }

    let snapped_border = snap_border_width(core.layout.params.border_width, output_scale);
    let active_color = core.active_theme.active_border_start_srgb;
    let inactive_color = core.active_theme.inactive_border_srgb;
    let urgent_color = core.active_theme.urgent_border_srgb;

    // 5. Special / Scratchpad overlay workspace (when open on this output) + single-quad `dim_special` backdrop!
    if is_special_open {
        non_cursor_occluder_above = true;
        push_group_popups(
            renderer,
            &core.windows,
            &out_rt.windows_scratch,
            true,
            output_loc,
            scale,
            sink,
        );
        let _ = push_group_windows(
            renderer,
            &mut core.windows,
            &core.rule_overrides,
            &out_rt.windows_scratch,
            true,
            true,
            snapped_border,
            (active_color, inactive_color, urgent_color),
            output_loc,
            scale,
            sink,
        );

        if dim_special_alpha > 0.001
            && let Some(mon) = core.layout.monitors.get(&output_id)
        {
            let dim_w = (mon.logical_rect.width.round() as i32).max(1);
            let dim_h = (mon.logical_rect.height.round() as i32).max(1);
            out_rt.special_dim_buffer.update(
                Size::from((dim_w, dim_h)),
                [0.0, 0.0, 0.0, dim_special_alpha],
            );
            let dim_elem = SolidColorRenderElement::from_buffer(
                &out_rt.special_dim_buffer,
                Point::<i32, Physical>::from((0, 0)),
                scale,
                1.0,
                Kind::Unspecified,
            );
            sink.push(SooprRenderElement::from(dim_elem));
        }
    }

    // 6. Regular workspace popups & windows (`02_WM_SPEC.md` §2.4: open `xdg_popup`s also occlude direct scanout).
    let count_before_reg_popups = sink.len();
    push_group_popups(
        renderer,
        &core.windows,
        &out_rt.windows_scratch,
        false,
        output_loc,
        scale,
        sink,
    );
    if sink.len() > count_before_reg_popups {
        non_cursor_occluder_above = true;
    }

    let scanout_state = push_group_windows(
        renderer,
        &mut core.windows,
        &core.rule_overrides,
        &out_rt.windows_scratch,
        false,
        non_cursor_occluder_above,
        snapped_border,
        (active_color, inactive_color, urgent_color),
        output_loc,
        scale,
        sink,
    );

    // 7. `Layer::Bottom` & `Layer::Background` (skipped when occluded by an opaque Fullscreen window).
    if !(has_fullscreen && scanout_state.scanout_eligible) {
        push_layer_list_elements(renderer, &bottom_layers, false, scale, sink);
        push_layer_list_elements(renderer, &background_layers, false, scale, sink);
    }

    scanout_state
}

fn push_layer_list_elements<R>(
    renderer: &mut R,
    layers: &[(DesktopLayerSurface, Point<i32, Logical>)],
    only_exclusive: bool,
    scale: Scale<f64>,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    for (layer, local_loc) in layers {
        if !layer.alive() || !surface_has_standard_or_fast_buffer(layer.wl_surface()) {
            continue;
        }
        if only_exclusive
            && layer.cached_state().keyboard_interactivity != KeyboardInteractivity::Exclusive
        {
            continue;
        }
        let layer_loc = local_loc.to_f64();
        let popups: Vec<_> = PopupManager::popups_for_surface(layer.wl_surface()).collect();
        for (popup, popup_rel_loc) in popups.into_iter().rev() {
            if !popup.alive() {
                continue;
            }
            let popup_geo = popup.geometry();
            let popup_logical = Point::<f64, Logical>::from((
                layer_loc.x + f64::from(popup_rel_loc.x - popup_geo.loc.x),
                layer_loc.y + f64::from(popup_rel_loc.y - popup_geo.loc.y),
            ));
            let popup_phys: Point<i32, Physical> = popup_logical.to_physical_precise_round(scale);
            let popup_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
                renderer,
                popup.wl_surface(),
                popup_phys,
                scale,
                1.0,
                Kind::Unspecified,
            );
            out.extend(popup_elems);
        }
    }

    for (layer, local_loc) in layers {
        if !layer.alive() || !surface_has_standard_or_fast_buffer(layer.wl_surface()) {
            continue;
        }
        if only_exclusive
            && layer.cached_state().keyboard_interactivity != KeyboardInteractivity::Exclusive
        {
            continue;
        }
        let layer_loc = local_loc.to_f64();
        let layer_phys: Point<i32, Physical> = layer_loc.to_physical_precise_round(scale);

        if let Some(tex_elem) =
            render_element_from_fast_shm_layer::<R::TextureId>(layer.wl_surface(), layer_phys, 1.0)
        {
            out.push(SooprRenderElement::from(tex_elem));
            continue;
        }

        let elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
            renderer,
            layer.wl_surface(),
            layer_phys,
            scale,
            1.0,
            Kind::Unspecified,
        );
        out.extend(elems);
    }
}

fn push_group_popups<R>(
    renderer: &mut R,
    windows: &slotmap::SlotMap<WindowId, crate::state::WindowCore>,
    visible: &[PositionedWindow<WindowId>],
    special_pass: bool,
    output_loc: Point<f64, Logical>,
    scale: Scale<f64>,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    for item in visible {
        if item.is_in_special_workspace != special_pass {
            continue;
        }
        let Some(win) = windows.get(item.window) else {
            continue;
        };
        if !win.is_mapped || !win.toplevel.alive() {
            continue;
        }
        let wl_surface = win.toplevel.wl_surface();
        let popups: Vec<_> = PopupManager::popups_for_surface(wl_surface).collect();
        for (popup, popup_rel_loc) in popups.into_iter().rev() {
            if !popup.alive() {
                continue;
            }
            let popup_geo = popup.geometry();
            let popup_logical = Point::<f64, Logical>::from((
                item.render_rect.x + f64::from(popup_rel_loc.x - popup_geo.loc.x),
                item.render_rect.y + f64::from(popup_rel_loc.y - popup_geo.loc.y),
            ));
            let popup_phys: Point<i32, Physical> =
                (popup_logical - output_loc).to_physical_precise_round(scale);
            let popup_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
                renderer,
                popup.wl_surface(),
                popup_phys,
                scale,
                1.0,
                Kind::Unspecified,
            );
            out.extend(popup_elems);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal zero-allocation render pass helper operating on disjoint CoreState fields"
)]
fn push_group_windows<R>(
    renderer: &mut R,
    windows: &mut slotmap::SlotMap<WindowId, crate::state::WindowCore>,
    rule_overrides: &slotmap::SparseSecondaryMap<WindowId, soopr_core::rules::DynamicRuleOverrides>,
    visible: &[PositionedWindow<WindowId>],
    special_pass: bool,
    upper_layer_occludes_scanout: bool,
    snapped_border: f64,
    palette_colors: ([f32; 4], [f32; 4], [f32; 4]),
    output_loc: Point<f64, Logical>,
    scale: Scale<f64>,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) -> DirectScanoutSceneState
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    let (active_color, inactive_color, urgent_color) = palette_colors;
    let mut scanout_state = DirectScanoutSceneState::default();

    for item in visible {
        if item.is_in_special_workspace != special_pass {
            continue;
        }
        let Some(win) = windows.get_mut(item.window) else {
            continue;
        };
        if !win.is_mapped || !win.toplevel.alive() {
            continue;
        }

        let dyn_rule = rule_overrides.get(item.window).copied().unwrap_or_default();
        let is_fullscreen = matches!(item.placement, WindowPlacement::Fullscreen { .. });

        let surface_alpha = if let Some(pair) = dyn_rule.opacity {
            if item.is_focused {
                pair.active
            } else {
                pair.inactive
            }
        } else {
            1.0_f32
        };

        let wl_surface = win.toplevel.wl_surface();
        let win_geo_loc = window_geometry_offset(wl_surface);
        let surf_logical = Point::<f64, Logical>::from((
            item.render_rect.x - f64::from(win_geo_loc.x),
            item.render_rect.y - f64::from(win_geo_loc.y),
        ));
        let surf_phys: Point<i32, Physical> =
            (surf_logical - output_loc).to_physical_precise_round(scale);

        // `02_WM_SPEC.md` §2.4: Direct scanout requires Fullscreen, no upper layer/popup/special/DnD
        // occluder, and `opacity >= 1.0`.
        let is_scanout_candidate = item.is_fullscreen_direct_scanout_candidate
            && !upper_layer_occludes_scanout
            && surface_alpha >= 1.0;

        if is_fullscreen && !special_pass {
            scanout_state.fullscreen_window = Some(item.window);
            scanout_state.fullscreen_is_focused = item.is_focused;
            scanout_state.rule_vrr_override = dyn_rule.vrr;
            scanout_state.scanout_eligible = is_scanout_candidate;
        }

        let kind = if is_scanout_candidate {
            Kind::ScanoutCandidate
        } else {
            Kind::Unspecified
        };

        let win_elems: Vec<SooprRenderElement<R>> = render_elements_from_surface_tree(
            renderer,
            wl_surface,
            surf_phys,
            scale,
            surface_alpha,
            kind,
        );
        out.extend(win_elems);

        // Fullscreen windows bypass all decorative borders (`02_WM_SPEC.md` §2.4).
        if !is_fullscreen && snapped_border > 0.0 {
            let color = if win.is_urgent {
                urgent_color
            } else if let Some(override_col) = dyn_rule.border_color {
                override_col
            } else if item.is_focused {
                active_color
            } else {
                inactive_color
            };
            push_hollow_border_elements(
                &mut win.border_strips,
                item.render_rect,
                snapped_border,
                color,
                output_loc,
                scale,
                out,
            );
        }
    }

    scanout_state
}

/// Post-repaint hook updating primary scanout output, `wl_surface.enter`, `wp-fractional-scale-v1`,
/// optional per-surface `linux-dmabuf` scanout/render tranches, `wp-presentation-time` feedback
/// extraction, `wp-fifo-v1` barrier release, and `wl_surface.frame` callbacks.
pub fn post_render_output(
    core: &CoreState,
    output_id: OutputId,
    render_states: Option<&RenderElementStates>,
    dmabuf_feedback: Option<&SurfaceDmabufFeedback>,
    scanout_window: Option<WindowId>,
    frame_time: Duration,
) -> (Option<OutputPresentationFeedback>, SmallVec<[Client; 16]>) {
    let mut unblocked_clients: SmallVec<[Client; 16]> = SmallVec::new();
    let Some(out_rt) = core.outputs.get(output_id) else {
        return (None, unblocked_clients);
    };
    let output = &out_rt.output;
    let output_frac_scale = output.current_scale().fractional_scale();
    let visible_windows = out_rt.windows_scratch.as_slice();

    let mut presentation_feedback = render_states.map(|_| OutputPresentationFeedback::new(output));

    let signal_fifo = |surf: &WlSurface,
                       states: &compositor::SurfaceData,
                       unblocked: &mut SmallVec<[Client; 16]>| {
        let barrier = states
            .cached_state
            .get::<FifoBarrierCachedState>()
            .current()
            .barrier
            .take();
        if let Some(barrier) = barrier {
            barrier.signal();
            if let Some(client) = surf.client() {
                push_unique_client(unblocked, client);
            }
        }
    };

    if let CursorImageStatus::Surface(ref cursor_surf) = core.cursor_status
        && cursor_surf.alive()
    {
        with_surfaces_surface_tree(cursor_surf, |surf, states| {
            output.enter(surf);
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(output_frac_scale);
            });
            signal_fifo(surf, states, &mut unblocked_clients);
        });
        if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
            take_presentation_feedback_surface_tree(
                cursor_surf,
                pf,
                |_, _| Some(output.clone()),
                |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
            );
        }
        send_frames_surface_tree(
            cursor_surf,
            output,
            frame_time,
            Some(Duration::ZERO),
            |_, _| Some(output.clone()),
        );
    }

    if let Some(ref dnd_surf) = core.dnd_icon
        && dnd_surf.alive()
    {
        with_surfaces_surface_tree(dnd_surf, |surf, states| {
            output.enter(surf);
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(output_frac_scale);
            });
            signal_fifo(surf, states, &mut unblocked_clients);
        });
        if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
            take_presentation_feedback_surface_tree(
                dnd_surf,
                pf,
                |_, _| Some(output.clone()),
                |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
            );
        }
        send_frames_surface_tree(
            dnd_surf,
            output,
            frame_time,
            Some(Duration::ZERO),
            |_, _| Some(output.clone()),
        );
    }

    let mapped_layers: Vec<DesktopLayerSurface> = {
        let map = layer_map_for_output(output);
        let collected: Vec<_> = map.layers().cloned().collect();
        // Architectural Invariant #3: Drop `LayerMap` guard before traversing surface trees!
        drop(map);
        collected
    };

    for layer in mapped_layers {
        if !layer.alive() {
            continue;
        }
        layer.with_surfaces(|surf, states| {
            output.enter(surf);
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(output_frac_scale);
            });
            if let Some(rs) = render_states {
                update_surface_primary_scanout_output(
                    surf,
                    output,
                    states,
                    None,
                    rs,
                    default_primary_scanout_output_compare,
                );
            }
            signal_fifo(surf, states, &mut unblocked_clients);
        });
        if let Some(fb) = dmabuf_feedback {
            layer.send_dmabuf_feedback(
                output,
                |surf, states| {
                    surface_primary_scanout_output(surf, states).or_else(|| Some(output.clone()))
                },
                |_, _| &fb.render_feedback,
            );
        }
        if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
            layer.take_presentation_feedback(
                pf,
                |surf, states| {
                    surface_primary_scanout_output(surf, states).or_else(|| Some(output.clone()))
                },
                |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
            );
        }
        layer.send_frame(output, frame_time, Some(Duration::ZERO), |surf, states| {
            surface_primary_scanout_output(surf, states).or_else(|| Some(output.clone()))
        });
    }

    for item in visible_windows {
        let Some(win) = core.windows.get(item.window) else {
            continue;
        };
        if !win.is_mapped || !win.toplevel.alive() {
            continue;
        }

        let wl_surface = win.toplevel.wl_surface();
        let use_scanout_tranche = scanout_window == Some(item.window);

        with_surfaces_surface_tree(wl_surface, |surf, states| {
            output.enter(surf);
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(output_frac_scale);
            });
            if let Some(rs) = render_states {
                update_surface_primary_scanout_output(
                    surf,
                    output,
                    states,
                    None,
                    rs,
                    default_primary_scanout_output_compare,
                );
            }
            signal_fifo(surf, states, &mut unblocked_clients);
        });

        if let Some(fb) = dmabuf_feedback {
            let chosen_fb = if use_scanout_tranche {
                &fb.scanout_feedback
            } else {
                &fb.render_feedback
            };
            send_dmabuf_feedback_surface_tree(
                wl_surface,
                output,
                surface_primary_scanout_output,
                |_, _| chosen_fb,
            );
        }

        if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
            take_presentation_feedback_surface_tree(
                wl_surface,
                pf,
                surface_primary_scanout_output,
                |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
            );
        }

        send_frames_surface_tree(
            wl_surface,
            output,
            frame_time,
            Some(Duration::ZERO),
            surface_primary_scanout_output,
        );

        for (popup, _) in PopupManager::popups_for_surface(wl_surface) {
            if !popup.alive() {
                continue;
            }
            let psurf = popup.wl_surface();
            with_surfaces_surface_tree(psurf, |surf, states| {
                output.enter(surf);
                fractional_scale::with_fractional_scale(states, |fs| {
                    fs.set_preferred_scale(output_frac_scale);
                });
                if let Some(rs) = render_states {
                    update_surface_primary_scanout_output(
                        surf,
                        output,
                        states,
                        None,
                        rs,
                        default_primary_scanout_output_compare,
                    );
                }
                signal_fifo(surf, states, &mut unblocked_clients);
            });
            if let Some(fb) = dmabuf_feedback {
                send_dmabuf_feedback_surface_tree(
                    psurf,
                    output,
                    surface_primary_scanout_output,
                    |_, _| &fb.render_feedback,
                );
            }
            if let (Some(pf), Some(rs)) = (&mut presentation_feedback, render_states) {
                take_presentation_feedback_surface_tree(
                    psurf,
                    pf,
                    surface_primary_scanout_output,
                    |surf, _| surface_presentation_feedback_flags_from_states(surf, None, rs),
                );
            }
            send_frames_surface_tree(
                psurf,
                output,
                frame_time,
                Some(Duration::ZERO),
                surface_primary_scanout_output,
            );
        }
    }

    (presentation_feedback, unblocked_clients)
}

/// Drains and fires `wl_callback.done(now_ms)` from **BOTH** `current()` and `pending()`
/// `SurfaceAttributes.frame_callbacks` across all active surfaces (`01_ARCHITECTURE.md` §4.1 Step 5).
///
/// Prevents lockscreen/Waybar/client freezes after S3 suspend/resume or `DpmsState::Off -> On`.
pub fn drain_current_and_pending_frame_callbacks(core: &CoreState) {
    let now_ms = u32::try_from(core.clock.now().as_millis()).unwrap_or(u32::MAX);
    let mut roots: Vec<WlSurface> = Vec::new();

    if let CursorImageStatus::Surface(ref s) = core.cursor_status
        && s.alive()
    {
        roots.push(s.clone());
    }
    if let Some(ref icon) = core.dnd_icon
        && icon.alive()
    {
        roots.push(icon.clone());
    }

    for tracked in core.tracked_layers.values() {
        let ls = tracked.desktop_layer.wl_surface();
        if ls.alive() {
            roots.push(ls.clone());
            for (popup, _) in PopupManager::popups_for_surface(ls) {
                if popup.alive() {
                    roots.push(popup.wl_surface().clone());
                }
            }
        }
    }

    for (_, win) in &core.windows {
        if win.toplevel.alive() {
            let ws = win.toplevel.wl_surface();
            roots.push(ws.clone());
            for (popup, _) in PopupManager::popups_for_surface(ws) {
                if popup.alive() {
                    roots.push(popup.wl_surface().clone());
                }
            }
        }
    }

    for root in &roots {
        drain_surface_tree_callbacks_dual(root, now_ms);
    }
}

/// Drains both `current().frame_callbacks` and `pending().frame_callbacks` on `root` and all subsurfaces.
pub fn drain_surface_tree_callbacks_dual(root: &WlSurface, now_ms: u32) {
    with_surfaces_surface_tree(root, |_, states| {
        let (current_cbs, pending_cbs) = {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let cur = std::mem::take(&mut attrs.current().frame_callbacks);
            let pend = std::mem::take(&mut attrs.pending().frame_callbacks);
            (cur, pend)
        };
        for cb in current_cbs {
            cb.done(now_ms);
        }
        for cb in pending_cbs {
            cb.done(now_ms);
        }
    });
}

/// Synthesizes a crisp hardware-plane pointer arrow `MemoryRenderBuffer` (`Argb8888`, `scale = 1`)
/// at physical pixel size clamped to `16..=64` so `DrmCompositor` copies it directly into the
/// hardware cursor BO even on fractional-scaled outputs (`1.25x`, `1.5x`, `2.0x`).
#[must_use]
pub fn create_default_cursor_buffer(scale: f64) -> MemoryRenderBuffer {
    let safe_scale = scale.clamp(1.0, 2.5);
    let dim = ((24.0 * safe_scale).round() as i32).clamp(24, 64);
    let len = usize::try_from(dim.saturating_mul(dim).saturating_mul(4)).unwrap_or(24 * 24 * 4);
    let mut pixels = vec![0_u8; len];

    let max_h = f64::from(dim) * 0.78;
    for y in 0..dim {
        let fy = f64::from(y);
        if fy > max_h {
            continue;
        }
        for x in 0..dim {
            let fx = f64::from(x);
            // Classic left-top pointer arrow silhouette + stem
            let in_head = fx >= 0.0 && fy >= fx && fx <= fy * 0.68 && fy <= max_h * 0.78;
            let in_tail = fy > max_h * 0.52
                && fy <= max_h
                && fx >= (fy - max_h * 0.52) * 0.45 + f64::from(dim) * 0.14
                && fx <= (fy - max_h * 0.52) * 0.45 + f64::from(dim) * 0.28;

            if !(in_head || in_tail) {
                continue;
            }

            let is_outline = x == 0
                || y == 0
                || (in_head && ((fx - fy * 0.68).abs() < 1.35 || (fy - max_h * 0.78).abs() < 1.35))
                || (in_tail
                    && ((fy - max_h).abs() < 1.35
                        || (fx - ((fy - max_h * 0.52) * 0.45 + f64::from(dim) * 0.14)).abs() < 1.25
                        || (fx - ((fy - max_h * 0.52) * 0.45 + f64::from(dim) * 0.28)).abs()
                            < 1.25));

            // Little-endian `Argb8888` bytes: `[B, G, R, A]` premultiplied
            let [b, g, r, a] = if is_outline {
                [18_u8, 18, 22, 255]
            } else {
                [248_u8, 248, 252, 255]
            };

            let idx = usize::try_from((y * dim + x) * 4).unwrap_or(0);
            if let Some(px) = pixels.get_mut(idx..idx + 4) {
                px.copy_from_slice(&[b, g, r, a]);
            }
        }
    }

    MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Argb8888,
        (dim, dim),
        1,
        Transform::Normal,
        None,
    )
}

/// Default presentation feedback flags when no hardware clock metadata is present.
pub const fn fallback_presentation_flags() -> wp_presentation_feedback::Kind {
    wp_presentation_feedback::Kind::Vsync
}

/// Reads the client-committed `xdg_surface.set_window_geometry` offset, defaulting to `(0, 0)`.
#[must_use]
pub fn window_geometry_offset(wl_surface: &WlSurface) -> Point<i32, Logical> {
    compositor::with_states(wl_surface, |states| {
        states
            .cached_state
            .get::<SurfaceCachedState>()
            .current()
            .geometry
            .map(|geo| geo.loc)
            .unwrap_or_default()
    })
}

fn push_hollow_border_elements<R>(
    strips: &mut [SolidColorBuffer; 4],
    rect: soopr_core::geometry::LogicalRect,
    border_w: f64,
    color: [f32; 4],
    output_loc: Point<f64, Logical>,
    scale: Scale<f64>,
    out: &mut impl ElementSink<SooprRenderElement<R>>,
) where
    R: Renderer + ImportAll + ImportMem,
{
    let inner_p1: Point<i32, Physical> = (Point::<f64, Logical>::from((rect.x, rect.y))
        - output_loc)
        .to_physical_precise_round(scale);
    let inner_p2: Point<i32, Physical> =
        (Point::<f64, Logical>::from((rect.x + rect.width, rect.y + rect.height)) - output_loc)
            .to_physical_precise_round(scale);
    let outer_p1: Point<i32, Physical> =
        (Point::<f64, Logical>::from((rect.x - border_w, rect.y - border_w)) - output_loc)
            .to_physical_precise_round(scale);
    let outer_p2: Point<i32, Physical> = (Point::<f64, Logical>::from((
        rect.x + rect.width + border_w,
        rect.y + rect.height + border_w,
    )) - output_loc)
        .to_physical_precise_round(scale);

    let top_h = (inner_p1.y - outer_p1.y).max(1);
    let bottom_h = (outer_p2.y - inner_p2.y).max(1);
    let left_w = (inner_p1.x - outer_p1.x).max(1);
    let right_w = (outer_p2.x - inner_p2.x).max(1);
    let outer_w = (outer_p2.x - outer_p1.x).max(1);
    let inner_h = (inner_p2.y - inner_p1.y).max(1);

    let [top, bottom, left, right] = strips;
    let unit_scale = Scale::from(1.0);
    top.update(Size::from((outer_w, top_h)), color);
    bottom.update(Size::from((outer_w, bottom_h)), color);
    left.update(Size::from((left_w, inner_h)), color);
    right.update(Size::from((right_w, inner_h)), color);

    for (buf, phys_loc) in [
        (&*top, outer_p1),
        (&*bottom, Point::from((outer_p1.x, inner_p2.y))),
        (&*left, Point::from((outer_p1.x, inner_p1.y))),
        (&*right, Point::from((inner_p2.x, inner_p1.y))),
    ] {
        let elem =
            SolidColorRenderElement::from_buffer(buf, phys_loc, unit_scale, 1.0, Kind::Unspecified);
        out.push(SooprRenderElement::from(elem));
    }
}

/// Helper keeping `OutputRuntime` scratch vectors cleanly initialized.
pub fn init_output_scratch() -> (
    Vec<SooprRenderElement<GlesRenderer>>,
    Vec<PositionedWindow<WindowId>>,
) {
    (Vec::with_capacity(64), Vec::with_capacity(24))
}

#[expect(
    dead_code,
    reason = "Type alias reserved for multi-output damage diagnostics"
)]
pub type OutputRenderRef<'a> = &'a OutputRuntime;

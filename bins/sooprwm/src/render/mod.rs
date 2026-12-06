use std::{sync::Mutex, time::Duration};

use smithay::{
    backend::renderer::{
        ImportAll, ImportMem, Renderer,
        element::{
            Kind, RenderElementStates, default_primary_scanout_output_compare,
            solid::{SolidColorBuffer, SolidColorRenderElement},
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            texture::TextureRenderElement,
        },
        gles::GlesRenderer,
    },
    desktop::{
        LayerSurface as DesktopLayerSurface, PopupManager, layer_map_for_output,
        utils::{
            send_frames_surface_tree, surface_primary_scanout_output,
            update_surface_primary_scanout_output, with_surfaces_surface_tree,
        },
    },
    input::pointer::{CursorImageAttributes, CursorImageStatus},
    utils::{IsAlive, Logical, Physical, Point, Scale, Size},
    wayland::{
        compositor, fractional_scale,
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
    state::{CoreState, OutputRuntime},
};

smithay::backend::renderer::element::render_elements! {
    pub SooprRenderElement<R> where R: ImportAll + ImportMem;
    Surface = WaylandSurfaceRenderElement<R>,
    Texture = TextureRenderElement<R::TextureId>,
    Solid = SolidColorRenderElement,
}

impl<R: Renderer> std::fmt::Debug for SooprRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Surface(el) => f.debug_tuple("Surface").field(el).finish(),
            Self::Texture(el) => f.debug_tuple("Texture").field(el).finish(),
            Self::Solid(el) => f.debug_tuple("Solid").field(el).finish(),
            Self::_GenericCatcher(el) => f.debug_tuple("_GenericCatcher").field(el).finish(),
        }
    }
}

/// Rebuilds the front-to-back render element list for `output_id` in-place using pre-allocated
/// scratch vectors (`Architectural Invariant #6: Zero Heap Allocation in Render Hot-Path`).
pub fn build_output_render_elements(
    renderer: &mut GlesRenderer,
    core: &mut CoreState,
    output_id: OutputId,
) {
    // Reset stale client cursor or DnD icon surfaces before borrowing `outputs`.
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
        return;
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
        return;
    };

    out_rt.render_elements_scratch.clear();
    if !out_rt.dpms_on {
        return;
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

    // 1. Frontmost: Custom client cursor surface (when active).
    if let CursorImageStatus::Surface(ref cursor_surf) = core.cursor_status {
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
        let cursor_elems: Vec<SooprRenderElement<GlesRenderer>> = render_elements_from_surface_tree(
            renderer,
            cursor_surf,
            cursor_phys,
            scale,
            1.0,
            Kind::Cursor,
        );
        out_rt.render_elements_scratch.extend(cursor_elems);
    }

    // 2. Drag-and-drop icon surface (when active).
    if let Some(ref dnd_surf) = core.dnd_icon {
        let dnd_phys: Point<i32, Physical> =
            (pointer_loc - output_loc).to_physical_precise_round(scale);
        let dnd_elems: Vec<SooprRenderElement<GlesRenderer>> = render_elements_from_surface_tree(
            renderer,
            dnd_surf,
            dnd_phys,
            scale,
            1.0,
            Kind::Unspecified,
        );
        out_rt.render_elements_scratch.extend(dnd_elems);
    }

    // 3. `Layer::Overlay` surfaces & popups (always above fullscreen, e.g., Fuzzel/OSD).
    let count_before_top_layers = out_rt.render_elements_scratch.len();
    push_layer_list_elements(
        renderer,
        &overlay_layers,
        false,
        scale,
        &mut out_rt.render_elements_scratch,
    );

    // 4. `Layer::Top` surfaces & popups (Waybar hides behind fullscreen windows per `02_WM_SPEC.md` §2.4,
    // while `Exclusive` launchers on `Layer::Top` remain visible above fullscreen).
    push_layer_list_elements(
        renderer,
        &top_layers,
        has_fullscreen,
        scale,
        &mut out_rt.render_elements_scratch,
    );
    let any_upper_layer_rendered = out_rt.render_elements_scratch.len() > count_before_top_layers;

    let snapped_border = snap_border_width(core.layout.params.border_width, output_scale);
    let active_color = core.active_theme.active_border_start_srgb;
    let inactive_color = core.active_theme.inactive_border_srgb;
    let urgent_color = core.active_theme.urgent_border_srgb;

    // 5. Special / Scratchpad overlay workspace (when open on this output) + single-quad `dim_special` backdrop!
    if is_special_open {
        push_group_popups(
            renderer,
            &core.windows,
            &out_rt.windows_scratch,
            true,
            output_loc,
            scale,
            &mut out_rt.render_elements_scratch,
        );
        push_group_windows(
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
            &mut out_rt.render_elements_scratch,
        );

        if dim_special_alpha > 0.001
            && let Some(mon) = core.layout.monitors.get(&output_id)
        {
            let dim_w = (mon.logical_rect.width.round() as i32).max(1);
            let dim_h = (mon.logical_rect.height.round() as i32).max(1);
            // Premultiplied black backdrop `[0, 0, 0, dim_special]`: 1 draw call, 0 FBO (`02_WM_SPEC.md` §1.4).
            out_rt
                .special_dim_buffer
                .update(Size::from((dim_w, dim_h)), [0.0, 0.0, 0.0, dim_special_alpha]);
            let dim_elem = SolidColorRenderElement::from_buffer(
                &out_rt.special_dim_buffer,
                Point::<i32, Physical>::from((0, 0)),
                scale,
                1.0,
                Kind::Unspecified,
            );
            out_rt
                .render_elements_scratch
                .push(SooprRenderElement::from(dim_elem));
        }
    }

    // 6. Regular workspace popups & windows (`Fullscreen` without border, or `Floating` above `Tiled`).
    push_group_popups(
        renderer,
        &core.windows,
        &out_rt.windows_scratch,
        false,
        output_loc,
        scale,
        &mut out_rt.render_elements_scratch,
    );
    push_group_windows(
        renderer,
        &mut core.windows,
        &core.rule_overrides,
        &out_rt.windows_scratch,
        false,
        any_upper_layer_rendered,
        snapped_border,
        (active_color, inactive_color, urgent_color),
        output_loc,
        scale,
        &mut out_rt.render_elements_scratch,
    );

    // 7. `Layer::Bottom` & `Layer::Background` (skipped when occluded by an opaque Fullscreen window).
    if !has_fullscreen {
        push_layer_list_elements(
            renderer,
            &bottom_layers,
            false,
            scale,
            &mut out_rt.render_elements_scratch,
        );
        push_layer_list_elements(
            renderer,
            &background_layers,
            false,
            scale,
            &mut out_rt.render_elements_scratch,
        );
    }
}

fn push_layer_list_elements(
    renderer: &mut GlesRenderer,
    layers: &[(DesktopLayerSurface, Point<i32, Logical>)],
    only_exclusive: bool,
    scale: Scale<f64>,
    out: &mut Vec<SooprRenderElement<GlesRenderer>>,
) {
    // First pass: popups belonging to layer surfaces at this level (front-to-back).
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
            let popup_elems: Vec<SooprRenderElement<GlesRenderer>> =
                render_elements_from_surface_tree(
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

    // Second pass: layer surfaces themselves (front-to-back).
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

        // Fast-released `wl_shm` background texture (`awww` optimization, `01_ARCHITECTURE.md` §4.3):
        if let Some(tex_elem) =
            render_element_from_fast_shm_layer(layer.wl_surface(), layer_phys, 1.0)
        {
            out.push(SooprRenderElement::from(tex_elem));
            continue;
        }

        let elems: Vec<SooprRenderElement<GlesRenderer>> = render_elements_from_surface_tree(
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

fn push_group_popups(
    renderer: &mut GlesRenderer,
    windows: &slotmap::SlotMap<WindowId, crate::state::WindowCore>,
    visible: &[PositionedWindow<WindowId>],
    special_pass: bool,
    output_loc: Point<f64, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<SooprRenderElement<GlesRenderer>>,
) {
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
            let popup_elems: Vec<SooprRenderElement<GlesRenderer>> =
                render_elements_from_surface_tree(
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
fn push_group_windows(
    renderer: &mut GlesRenderer,
    windows: &mut slotmap::SlotMap<WindowId, crate::state::WindowCore>,
    rule_overrides: &slotmap::SparseSecondaryMap<
        WindowId,
        soopr_core::rules::DynamicRuleOverrides,
    >,
    visible: &[PositionedWindow<WindowId>],
    special_pass: bool,
    upper_layer_occludes_scanout: bool,
    snapped_border: f64,
    palette_colors: ([f32; 4], [f32; 4], [f32; 4]),
    output_loc: Point<f64, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<SooprRenderElement<GlesRenderer>>,
) {
    let (active_color, inactive_color, urgent_color) = palette_colors;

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

        let surface_alpha = if is_fullscreen {
            1.0_f32
        } else if let Some(pair) = dyn_rule.opacity {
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

        let kind = if item.is_fullscreen_direct_scanout_candidate
            && !upper_layer_occludes_scanout
            && surface_alpha >= 1.0
        {
            Kind::ScanoutCandidate
        } else {
            Kind::Unspecified
        };

        let win_elems: Vec<SooprRenderElement<GlesRenderer>> = render_elements_from_surface_tree(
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
}

/// Updates surface primary scanout tracking, `wl_surface.enter`, `wp-fractional-scale-v1`
/// preferred scale notifications, and `wl_surface.frame` callbacks for all visible surfaces on `output_id`.
pub fn post_render_output(
    core: &CoreState,
    output_id: OutputId,
    render_states: Option<&RenderElementStates>,
    frame_time: Duration,
) {
    let Some(out_rt) = core.outputs.get(output_id) else {
        return;
    };
    let output = &out_rt.output;
    let output_frac_scale = output.current_scale().fractional_scale();
    let visible_windows = out_rt.windows_scratch.as_slice();

    if let CursorImageStatus::Surface(ref cursor_surf) = core.cursor_status
        && cursor_surf.alive()
    {
        with_surfaces_surface_tree(cursor_surf, |surf, states| {
            output.enter(surf);
            fractional_scale::with_fractional_scale(states, |fs| {
                fs.set_preferred_scale(output_frac_scale);
            });
        });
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
        });
        send_frames_surface_tree(
            dnd_surf,
            output,
            frame_time,
            Some(Duration::ZERO),
            |_, _| Some(output.clone()),
        );
    }

    // Deliver `output.enter`, fractional scale updates, and `wl_surface.frame` callbacks to mapped
    // `wlr-layer-shell-v1` surfaces (Waybar, Fuzzel/Rofi, `awww` animations).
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
        });
        layer.send_frame(
            output,
            frame_time,
            Some(Duration::ZERO),
            |surf, states| {
                surface_primary_scanout_output(surf, states).or_else(|| Some(output.clone()))
            },
        );
    }

    for item in visible_windows {
        let Some(win) = core.windows.get(item.window) else {
            continue;
        };
        if !win.is_mapped || !win.toplevel.alive() {
            continue;
        }

        let wl_surface = win.toplevel.wl_surface();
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
        });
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
            });
            send_frames_surface_tree(
                psurf,
                output,
                frame_time,
                Some(Duration::ZERO),
                surface_primary_scanout_output,
            );
        }
    }
}

/// Reads the client-committed `xdg_surface.set_window_geometry` offset, defaulting to `(0, 0)`.
#[must_use]
pub fn window_geometry_offset(
    wl_surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> Point<i32, Logical> {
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

fn push_hollow_border_elements(
    strips: &mut [SolidColorBuffer; 4],
    rect: soopr_core::geometry::LogicalRect,
    border_w: f64,
    color: [f32; 4],
    output_loc: Point<f64, Logical>,
    scale: Scale<f64>,
    out: &mut Vec<SooprRenderElement<GlesRenderer>>,
) {
    // Compute physical border edges directly on the physical grid so fractional scales (1.25x, 1.5x)
    // render crisp uniform borders without 1-px integer rounding jitter.
    let inner_p1: Point<i32, Physical> =
        (Point::<f64, Logical>::from((rect.x, rect.y)) - output_loc)
            .to_physical_precise_round(scale);
    let inner_p2: Point<i32, Physical> = (Point::<f64, Logical>::from((
        rect.x + rect.width,
        rect.y + rect.height,
    )) - output_loc)
        .to_physical_precise_round(scale);
    let outer_p1: Point<i32, Physical> = (Point::<f64, Logical>::from((
        rect.x - border_w,
        rect.y - border_w,
    )) - output_loc)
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
    // Use `Scale::from(1.0)` when sizing `SolidColorBuffer` directly in physical pixels!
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
        let elem = SolidColorRenderElement::from_buffer(
            buf,
            phys_loc,
            unit_scale,
            1.0,
            Kind::Unspecified,
        );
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

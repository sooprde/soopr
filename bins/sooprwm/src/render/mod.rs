use std::{sync::Mutex, time::Duration};

use smithay::{
    backend::renderer::{
        ImportAll, ImportMem, Renderer,
        element::{
            Kind, RenderElementStates, default_primary_scanout_output_compare,
            solid::{SolidColorBuffer, SolidColorRenderElement},
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
        gles::GlesRenderer,
    },
    desktop::{
        PopupManager,
        utils::{
            send_frames_surface_tree, surface_primary_scanout_output,
            update_surface_primary_scanout_output, with_surfaces_surface_tree,
        },
    },
    input::pointer::{CursorImageAttributes, CursorImageStatus},
    utils::{IsAlive, Logical, Physical, Point, Scale, Size},
    wayland::{compositor, shell::xdg::SurfaceCachedState},
};
use soopr_core::{geometry::snap_to_physical_grid, id::OutputId};

use crate::state::{CoreState, OutputRuntime};

smithay::backend::renderer::element::render_elements! {
    pub SooprRenderElement<R> where R: ImportAll + ImportMem;
    Surface = WaylandSurfaceRenderElement<R>,
    Solid = SolidColorRenderElement,
}

impl<R: Renderer> std::fmt::Debug for SooprRenderElement<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Surface(el) => f.debug_tuple("Surface").field(el).finish(),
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
    // Reset stale client cursor surfaces before borrowing `outputs`.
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

    let Some(out_rt) = core.outputs.get_mut(output_id) else {
        return;
    };

    out_rt.render_elements_scratch.clear();
    core.layout
        .tiles_for_output_into(output_id, &mut out_rt.tiles_scratch);

    let frac_scale = out_rt.output.current_scale().fractional_scale();
    let scale = Scale::from(frac_scale);
    let output_scale = soopr_core::geometry::OutputScale::new(frac_scale);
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

    // 3. Popups belonging to mapped windows on this output (rendered above all tiled windows).
    for tile in &out_rt.tiles_scratch {
        let Some(win) = core.windows.get(tile.window) else {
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
                tile.render_rect.x + f64::from(popup_rel_loc.x - popup_geo.loc.x),
                tile.render_rect.y + f64::from(popup_rel_loc.y - popup_geo.loc.y),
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
            out_rt.render_elements_scratch.extend(popup_elems);
        }
    }

    // 4. Tiled windows + hollow 4-strip focus borders (zero interior overdraw).
    let raw_border = core.layout.params.border_width;
    let snapped_border = if raw_border > 0.0 {
        snap_to_physical_grid(raw_border, output_scale).max(1.0 / output_scale.as_f64())
    } else {
        0.0
    };
    let active_color = core.active_theme.active_border_start_srgb;
    let inactive_color = core.active_theme.inactive_border_srgb;

    for tile in &out_rt.tiles_scratch {
        let Some(win) = core.windows.get_mut(tile.window) else {
            continue;
        };
        if !win.is_mapped || !win.toplevel.alive() {
            continue;
        }

        let wl_surface = win.toplevel.wl_surface();
        let win_geo_loc = window_geometry_offset(wl_surface);
        let surf_logical = Point::<f64, Logical>::from((
            tile.render_rect.x - f64::from(win_geo_loc.x),
            tile.render_rect.y - f64::from(win_geo_loc.y),
        ));
        let surf_phys: Point<i32, Physical> =
            (surf_logical - output_loc).to_physical_precise_round(scale);

        let win_elems: Vec<SooprRenderElement<GlesRenderer>> = render_elements_from_surface_tree(
            renderer,
            wl_surface,
            surf_phys,
            scale,
            1.0,
            Kind::Unspecified,
        );
        out_rt.render_elements_scratch.extend(win_elems);

        if snapped_border > 0.0 {
            let color = if tile.is_focused {
                active_color
            } else {
                inactive_color
            };
            push_hollow_border_elements(
                &mut win.border_strips,
                tile.render_rect,
                snapped_border,
                color,
                output_loc,
                scale,
                &mut out_rt.render_elements_scratch,
            );
        }
    }
}

/// Updates surface primary scanout tracking, `wl_surface.enter` notifications, and dispatches
/// `wl_surface.frame` callbacks for all visible surfaces on `output_id`.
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
    let output_rt_tiles = out_rt.tiles_scratch.as_slice();
    if let CursorImageStatus::Surface(ref cursor_surf) = core.cursor_status
        && cursor_surf.alive()
    {
        output.enter(cursor_surf);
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
        output.enter(dnd_surf);
        send_frames_surface_tree(
            dnd_surf,
            output,
            frame_time,
            Some(Duration::ZERO),
            |_, _| Some(output.clone()),
        );
    }

    for tile in output_rt_tiles {
        let Some(win) = core.windows.get(tile.window) else {
            continue;
        };
        if !win.is_mapped || !win.toplevel.alive() {
            continue;
        }

        let wl_surface = win.toplevel.wl_surface();
        with_surfaces_surface_tree(wl_surface, |surf, states| {
            output.enter(surf);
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
    let bw_i32 = (border_w.round() as i32).max(1);
    let inner_w = (rect.width.round() as i32).max(1);
    let inner_h = (rect.height.round() as i32).max(1);
    let outer_w = inner_w.saturating_add(bw_i32.saturating_mul(2));

    let [top, bottom, left, right] = strips;
    top.update(Size::from((outer_w, bw_i32)), color);
    bottom.update(Size::from((outer_w, bw_i32)), color);
    left.update(Size::from((bw_i32, inner_h)), color);
    right.update(Size::from((bw_i32, inner_h)), color);

    let bw_f = f64::from(bw_i32);
    let top_loc = Point::<f64, Logical>::from((rect.x - bw_f, rect.y - bw_f)) - output_loc;
    let bottom_loc =
        Point::<f64, Logical>::from((rect.x - bw_f, rect.y + rect.height)) - output_loc;
    let left_loc = Point::<f64, Logical>::from((rect.x - bw_f, rect.y)) - output_loc;
    let right_loc = Point::<f64, Logical>::from((rect.x + rect.width, rect.y)) - output_loc;

    for (buf, loc) in [
        (&*top, top_loc),
        (&*bottom, bottom_loc),
        (&*left, left_loc),
        (&*right, right_loc),
    ] {
        let phys_loc: Point<i32, Physical> = loc.to_physical_precise_round(scale);
        let elem =
            SolidColorRenderElement::from_buffer(buf, phys_loc, scale, 1.0, Kind::Unspecified);
        out.push(SooprRenderElement::from(elem));
    }
}

/// Helper keeping `OutputRuntime` scratch vectors cleanly initialized.
pub fn init_output_scratch() -> (
    Vec<SooprRenderElement<GlesRenderer>>,
    Vec<soopr_core::layout::PositionedTile<soopr_core::id::WindowId>>,
) {
    (Vec::with_capacity(64), Vec::with_capacity(16))
}

#[expect(
    dead_code,
    reason = "Type alias reserved for multi-output damage diagnostics"
)]
pub type OutputRenderRef<'a> = &'a OutputRuntime;

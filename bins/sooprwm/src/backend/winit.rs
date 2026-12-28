use std::time::Duration;

use slotmap::SlotMap;
use smithay::{
    backend::{
        egl::EGLDevice,
        renderer::{
            ImportDma, ImportEgl, ImportMemWl, damage::OutputDamageTracker,
            element::solid::SolidColorBuffer, gles::GlesRenderer,
        },
        winit::{self, WinitEvent, WinitGraphicsBackend},
    },
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::{
            LoopHandle,
            timer::{TimeoutAction, Timer},
        },
        wayland_server::DisplayHandle,
    },
    utils::{Clock, Monotonic, Time, Transform},
    wayland::{dmabuf::DmabufFeedbackBuilder, presentation::Refresh},
};
use soopr_config::SooprConfig;
use soopr_core::{
    animation::AnimTrack,
    geometry::{LogicalRect, OutputScale},
    id::{OutputId, WindowId},
    layout::{Layout, LayoutOp},
};

use crate::{
    backend::{Backend, RedrawState},
    protocols::{WaylandProtocolStates, session::FAIL_CLOSED_LOCK_BACKDROP},
    render::{
        blur::OutputBlurState, build_output_render_elements, fallback_presentation_flags,
        flush_unblocked_clients, init_output_scratch, post_render_output, pre_repaint_output,
    },
    state::{OutputRuntime, State},
};

/// Nested Wayland/X11 development backend powered by `smithay::backend::winit`.
pub struct WinitBackend {
    pub graphics: WinitGraphicsBackend<GlesRenderer>,
    pub output_id: OutputId,
    /// Forces `age = 0` across swapchain buffers upon startup, config reload, and window resize.
    pub full_redraw: u8,
}

fn host_refresh(graphics: &WinitGraphicsBackend<GlesRenderer>) -> i32 {
    graphics
        .window()
        .current_monitor()
        .and_then(|monitor| monitor.current_video_mode())
        .and_then(|mode| mode.refresh_rate_millihertz())
        .and_then(|rate| i32::try_from(rate.get()).ok())
        .unwrap_or(60_000)
}

/// Initializes the Winit window, GLES renderer, SHM/DMA-BUF formats, `wl_output` global,
/// initial `Layout` output entry, and `calloop` event source.
pub fn init_winit(
    display_handle: &DisplayHandle,
    loop_handle: &LoopHandle<'static, State>,
    config: &SooprConfig,
    outputs: &mut SlotMap<OutputId, OutputRuntime>,
    layout: &mut Layout<WindowId>,
    protocols: &mut WaylandProtocolStates,
) -> Result<WinitBackend, String> {
    let (mut graphics, winit_evt_loop) = winit::init::<GlesRenderer>()
        .map_err(|err| format!("failed to initialize Smithay Winit backend: {err}"))?;

    protocols
        .shm_state
        .update_formats(graphics.renderer().shm_formats());

    let render_node = EGLDevice::device_for_display(graphics.renderer().egl_context().display())
        .ok()
        .and_then(|device| device.try_get_render_node().ok().flatten());
    let dmabuf_formats = graphics.renderer().dmabuf_formats();

    if let Some(node) = render_node
        && let Ok(default_feedback) =
            DmabufFeedbackBuilder::new(node.dev_id(), dmabuf_formats.clone()).build()
    {
        let _dmabuf_global = protocols
            .dmabuf_state
            .create_global_with_default_feedback::<State>(display_handle, &default_feedback);
    } else {
        let _dmabuf_global = protocols
            .dmabuf_state
            .create_global::<State>(display_handle, dmabuf_formats);
    }

    if let Err(err) = graphics.renderer().bind_wl_display(display_handle) {
        tracing::debug!(error = ?err, "Optional EGL wl_drm binding unavailable; using linux-dmabuf");
    }

    let size = graphics.window_size();
    let host_scale = graphics.scale_factor();

    let cfg_override = config
        .output
        .iter()
        .rev()
        .find(|o| o.match_name == "winit" || o.match_name == "*");
    let effective_scale = cfg_override.map_or(host_scale, |o| OutputScale::new(o.scale).as_f64());
    let effective_pos = cfg_override
        .and_then(|o| o.position)
        .map_or((0, 0), |[x, y]| (x, y));

    let mode = Mode {
        size,
        refresh: host_refresh(&graphics),
    };

    let output = Output::new(
        String::from("winit"),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: String::from("soopr"),
            model: String::from("Winit Nested Output"),
            serial_number: String::from("Unknown"),
        },
    );

    let global = output.create_global::<State>(display_handle);
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        Some(Scale::Fractional(effective_scale)),
        Some(effective_pos.into()),
    );
    output.set_preferred(mode);

    let logical_rect = output_logical_rect(&output, mode, effective_scale);
    let damage_tracker = OutputDamageTracker::from_output(&output);
    let (render_elements_scratch, windows_scratch) = init_output_scratch();

    let output_id = outputs.insert(OutputRuntime {
        output,
        global,
        damage_tracker,
        redraw_state: RedrawState::Queued,
        dpms_on: true,
        lock_surface: None,
        lock_backdrop_buffer: SolidColorBuffer::default(),
        special_dim_buffer: SolidColorBuffer::default(),
        render_elements_scratch,
        windows_scratch,
        outgoing_windows_scratch: Vec::with_capacity(24),
        blur_state: OutputBlurState::default(),
        workspace_anim: None,
        special_dim_anim: AnimTrack::settled(0.0),
        has_active_animations: false,
        xray_throttle_timer_armed: false,
    });

    layout.apply(LayoutOp::AddOutput {
        id: output_id,
        logical_rect,
        scale: OutputScale::new(effective_scale),
    });

    loop_handle
        .insert_source(winit_evt_loop, move |event, (), state| {
            handle_winit_event(state, output_id, event);
        })
        .map_err(|err| format!("failed to register Winit event source in calloop: {err}"))?;

    Ok(WinitBackend {
        graphics,
        output_id,
        full_redraw: 4,
    })
}

fn handle_winit_event(state: &mut State, output_id: OutputId, event: WinitEvent) {
    match event {
        WinitEvent::Resized { size, scale_factor } => {
            let cfg_scale = state
                .core
                .config
                .output
                .iter()
                .rev()
                .find(|o| o.match_name == "winit" || o.match_name == "*")
                .map(|o| OutputScale::new(o.scale).as_f64());
            let effective_scale = cfg_scale.unwrap_or(scale_factor);

            let refresh = match &state.backend {
                Backend::Winit(wb) => host_refresh(&wb.graphics),
                _ => return,
            };
            let maybe_logical_rect = state.core.outputs.get_mut(output_id).map(|out_rt| {
                let mode = Mode { size, refresh };
                out_rt.output.change_current_state(
                    Some(mode),
                    None,
                    Some(Scale::Fractional(effective_scale)),
                    None,
                );
                out_rt.output.set_preferred(mode);
                output_logical_rect(&out_rt.output, mode, effective_scale)
            });

            if let Some(logical_rect) = maybe_logical_rect {
                state.core.layout.apply(LayoutOp::UpdateOutput {
                    id: output_id,
                    logical_rect,
                    scale: OutputScale::new(effective_scale),
                });
                state.rearrange_layers_for_output(output_id);
                state.configure_lock_surface_for_output(output_id);
                state.refresh_output_capture_constraints(output_id);
                state.core.ipc.mark_outputs_dirty();
                state.sync_layout_and_focus();
            }

            if let Backend::Winit(winit_backend) = &mut state.backend {
                winit_backend.full_redraw = 4;
            }
            schedule_winit_redraw(state, output_id);
        }
        WinitEvent::Focus(focused) => {
            tracing::debug!(focused, "Winit host window focus state changed");
            if !focused {
                state.release_all_pressed_keys();
            }
        }
        WinitEvent::Input(input_event) => {
            state.process_input_event_windowed(output_id, input_event);
        }
        WinitEvent::Redraw => {
            render_winit(state, output_id);
        }
        WinitEvent::CloseRequested => {
            tracing::info!("Winit window close requested; stopping compositor event loop");
            state.core.loop_signal.stop();
        }
    }
}

pub fn schedule_winit_redraw(state: &mut State, output_id: OutputId) {
    let should_schedule = state
        .core
        .outputs
        .get_mut(output_id)
        .is_some_and(|out_rt| out_rt.redraw_state.queue_redraw(&state.core.loop_handle));

    if should_schedule && let Backend::Winit(winit_backend) = &mut state.backend {
        winit_backend.graphics.window().request_redraw();
    }
}

/// Renders the output scene (client surfaces, popups, borders, special scratchpad dim overlay,
/// custom cursor, and dark backdrop) via `OutputDamageTracker` using disjoint borrows.
pub fn render_winit(state: &mut State, output_id: OutputId) {
    if crate::greeter::hold_last_frame(state, output_id) {
        return;
    }
    if !state.core.outputs.contains_key(output_id) {
        return;
    }

    state.core.clock.sync_live();
    let refresh_mhz = state
        .core
        .outputs
        .get(output_id)
        .and_then(|rt| rt.output.current_mode())
        .map_or(60_000_u64, |m| {
            u64::try_from(m.refresh.max(1_000)).unwrap_or(60_000)
        });
    let period = Duration::from_nanos(1_000_000_000_000 / refresh_mhz);
    let mono_now = Clock::<Monotonic>::new().now();
    let frame_target = Time::<Monotonic>::from(Duration::from(mono_now).saturating_add(period));
    pre_repaint_output(state, output_id, frame_target);

    let Backend::Winit(winit_backend) = &mut state.backend else {
        return;
    };
    let core = &mut state.core;

    winit_backend.full_redraw = winit_backend.full_redraw.saturating_sub(1);
    let render_outcome = build_render_and_submit(winit_backend, core, output_id);

    // The shared renderer already draws named and client cursors at the guest scale.
    winit_backend.graphics.window().set_cursor_visible(false);

    let frame_time = core.clock.now();

    if let Some((had_damage, render_states)) = render_outcome {
        let (mut pres_feedback, unblocked_clients) = post_render_output(
            core,
            output_id,
            Some(&render_states),
            None,
            None,
            frame_time,
        );

        if had_damage {
            if let Some(mut fb) = pres_feedback.take() {
                fb.presented(
                    Clock::<Monotonic>::new().now(),
                    Refresh::fixed(period),
                    0,
                    fallback_presentation_flags(),
                );
            }
            if let Some(out_rt) = core.outputs.get_mut(output_id) {
                out_rt.redraw_state.mark_waiting_for_vblank();
                if out_rt.has_active_animations {
                    out_rt.redraw_state.mark_animation_redraw_needed();
                }
                if out_rt.redraw_state.on_vblank() || winit_backend.full_redraw > 0 {
                    winit_backend.graphics.window().request_redraw();
                }
            }
        } else {
            if let Some(mut discarded) = pres_feedback.take() {
                discarded.discarded();
            }
            if let Some(out_rt) = core.outputs.get_mut(output_id) {
                if out_rt.has_active_animations || winit_backend.full_redraw > 0 {
                    match core.loop_handle.insert_source(
                        Timer::from_duration(period),
                        move |_, (), state| {
                            let needs_redraw = state
                                .core
                                .outputs
                                .get_mut(output_id)
                                .is_some_and(|rt| rt.redraw_state.on_vblank());
                            if needs_redraw && let Backend::Winit(wb) = &mut state.backend {
                                wb.graphics.window().request_redraw();
                            }
                            TimeoutAction::Drop
                        },
                    ) {
                        Ok(token) => {
                            out_rt.redraw_state.mark_waiting_for_estimated_vblank(token);
                            out_rt.redraw_state.mark_animation_redraw_needed();
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "Failed to arm estimated VBlank timer");
                            out_rt.redraw_state = RedrawState::Idle;
                        }
                    }
                } else {
                    out_rt.redraw_state = RedrawState::Idle;
                }
            }
        }

        flush_unblocked_clients(state, unblocked_clients);
        if state.is_session_locked() {
            state.mark_output_presented_while_locked(output_id);
        }
        if had_damage {
            state.notify_output_capture_damage(output_id);
        }
    }
}

// Imports and offscreen passes can leave the renderer surfaceless. Querying
// EGL_EXT_buffer_age in that state fails on Mesa and forces full repaint.
fn current_buffer_age(graphics: &mut WinitGraphicsBackend<GlesRenderer>) -> usize {
    if !graphics.egl_surface().is_current() {
        let context = std::ptr::from_ref(graphics.renderer().egl_context());
        // SAFETY: Winit exposes the renderer through &mut self and the surface
        // through &self. Neither field moves or mutates between these borrows.
        // The context and surface are used only on this compositor thread.
        if unsafe { (*context).make_current_with_surface(graphics.egl_surface()) }.is_err() {
            return 0;
        }
    }
    graphics.buffer_age().unwrap_or(0)
}

fn build_render_and_submit(
    winit_backend: &mut WinitBackend,
    core: &mut crate::state::CoreState,
    output_id: OutputId,
) -> Option<(
    bool,
    smithay::backend::renderer::element::RenderElementStates,
)> {
    build_output_render_elements(winit_backend.graphics.renderer(), core, output_id);

    let clear_color = if !core.outputs.get(output_id).is_none_or(|rt| rt.dpms_on) {
        [0.0, 0.0, 0.0, 1.0]
    } else if core.session_lock.is_locked() {
        FAIL_CLOSED_LOCK_BACKDROP
    } else {
        core.theme_anim
            .backdrop
            .value_at(core.clock.animation_now())
    };

    let out_rt = core.outputs.get_mut(output_id)?;
    let age = if std::mem::take(&mut out_rt.blur_state.full_damage_pending)
        || winit_backend.full_redraw > 0
    {
        0
    } else {
        current_buffer_age(&mut winit_backend.graphics)
    };
    let render_res = {
        let (renderer, mut framebuffer) = match winit_backend.graphics.bind() {
            Ok(pair) => pair,
            Err(err) => {
                tracing::error!(error = %err, "Failed to bind Winit framebuffer");
                out_rt.redraw_state = RedrawState::Idle;
                return None;
            }
        };
        out_rt.damage_tracker.render_output(
            renderer,
            &mut framebuffer,
            age,
            out_rt.render_elements_scratch.as_slice(),
            clear_color,
        )
    };
    // Drop transient `WaylandSurfaceRenderElement` buffer handles immediately (preserving `Vec` capacity!).
    out_rt.render_elements_scratch.clear();

    match render_res {
        Ok(render_output_result) => {
            let had_damage = if let Some(damage) = render_output_result.damage {
                tracing::debug!(
                    mono_us = crate::monotonic_us(),
                    age,
                    ?damage,
                    "Submitting Winit damage"
                );
                winit_backend.graphics.window().pre_present_notify();
                if let Err(err) = winit_backend.graphics.submit(Some(damage.as_slice())) {
                    tracing::error!(error = %err, "Failed to submit Winit EGL frame");
                }
                true
            } else {
                false
            };
            Some((had_damage, render_output_result.states))
        }
        Err(err) => {
            tracing::error!(error = %err, "OutputDamageTracker failed to render Winit output");
            out_rt.redraw_state = RedrawState::Idle;
            None
        }
    }
}

fn output_logical_rect(output: &Output, mode: Mode, scale_factor: f64) -> LogicalRect {
    let safe_scale = OutputScale::new(scale_factor).as_f64();
    let loc = output.current_location().to_f64();
    let size = output
        .current_transform()
        .transform_size(mode.size)
        .to_f64()
        .to_logical(safe_scale);
    LogicalRect::new(loc.x, loc.y, size.w, size.h)
}

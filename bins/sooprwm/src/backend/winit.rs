use std::time::Duration;

use slotmap::SlotMap;
use smithay::{
    backend::{
        renderer::{
            damage::OutputDamageTracker, element::surface::WaylandSurfaceRenderElement,
            gles::GlesRenderer,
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
    utils::Transform,
};
use soopr_core::id::OutputId;

use crate::{
    backend::{Backend, RedrawState},
    state::{OutputRuntime, State},
};

/// Nested Wayland/X11 development backend powered by `smithay::backend::winit`.
pub struct WinitBackend {
    pub graphics: WinitGraphicsBackend<GlesRenderer>,
    pub output_id: OutputId,
    /// Forces `age = 0` across swapchain buffers upon startup and window resize.
    pub full_redraw: u8,
}

/// Initializes the Winit window, GLES renderer, Wayland `wl_output` global, and `calloop` source.
pub fn init_winit(
    display_handle: &DisplayHandle,
    loop_handle: &LoopHandle<'static, State>,
    outputs: &mut SlotMap<OutputId, OutputRuntime>,
) -> Result<WinitBackend, String> {
    let (graphics, winit_evt_loop) = winit::init::<GlesRenderer>()
        .map_err(|err| format!("failed to initialize Smithay Winit backend: {err}"))?;

    let size = graphics.window_size();
    let scale_factor = graphics.scale_factor();

    let mode = Mode {
        size,
        refresh: 60_000,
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
        Some(Scale::Fractional(scale_factor)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);

    let damage_tracker = OutputDamageTracker::from_output(&output);
    let output_id = outputs.insert(OutputRuntime {
        output,
        global,
        damage_tracker,
        redraw_state: RedrawState::Queued,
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
            if let Some(out_rt) = state.core.outputs.get_mut(output_id) {
                let mode = Mode {
                    size,
                    refresh: 60_000,
                };
                out_rt.output.change_current_state(
                    Some(mode),
                    None,
                    Some(Scale::Fractional(scale_factor)),
                    None,
                );
                out_rt.output.set_preferred(mode);
            }
            let Backend::Winit(winit_backend) = &mut state.backend;
            winit_backend.full_redraw = 4;
            schedule_winit_redraw(state, output_id);
        }
        WinitEvent::Focus(focused) => {
            tracing::debug!(focused, "Winit host window focus state changed");
        }
        WinitEvent::Input(_input_event) => {
            // Milestone 1 wires keyboard XKB + pointer input into SeatState.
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

    if should_schedule {
        let Backend::Winit(winit_backend) = &mut state.backend;
        winit_backend.graphics.window().request_redraw();
    }
}

/// Renders a solid dark background `[0.09, 0.09, 0.12, 1.0]` via `OutputDamageTracker`.
pub fn render_winit(state: &mut State, output_id: OutputId) {
    let Backend::Winit(winit_backend) = &mut state.backend;
    let Some(out_rt) = state.core.outputs.get_mut(output_id) else {
        return;
    };

    let clear_color = if state.core.active_theme.is_dark {
        state.core.config.background_color
    } else {
        state.core.active_theme.backdrop_srgb
    };
    winit_backend.full_redraw = winit_backend.full_redraw.saturating_sub(1);
    let age = if winit_backend.full_redraw > 0 {
        0
    } else {
        winit_backend.graphics.buffer_age().unwrap_or(0)
    };

    let render_res = {
        let (renderer, mut framebuffer) = match winit_backend.graphics.bind() {
            Ok(pair) => pair,
            Err(err) => {
                tracing::error!(error = %err, "Failed to bind Winit graphics backend");
                out_rt.redraw_state = RedrawState::Idle;
                return;
            }
        };

        let empty_elements: &[WaylandSurfaceRenderElement<GlesRenderer>] = &[];
        out_rt.damage_tracker.render_output(
            renderer,
            &mut framebuffer,
            age,
            empty_elements,
            clear_color,
        )
    };

    match render_res {
        Ok(render_output_result) => {
            if let Some(damage) = render_output_result.damage {
                winit_backend.graphics.window().pre_present_notify();
                if let Err(err) = winit_backend.graphics.submit(Some(damage.as_slice())) {
                    tracing::error!(error = %err, "Failed to submit Winit EGL frame");
                }
                out_rt.redraw_state.mark_waiting_for_vblank();
                if out_rt.redraw_state.on_vblank() || winit_backend.full_redraw > 0 {
                    winit_backend.graphics.window().request_redraw();
                }
            } else {
                // Zero damage (`EmptyFrame`): pace next callback via estimated VBlank timer
                // (1_000_000_000_000 ps / refresh_mhz -> ns), then settle to `RedrawState::Idle`.
                let refresh_mhz = out_rt.output.current_mode().map_or(60_000_u64, |m| {
                    u64::try_from(m.refresh.max(1_000)).unwrap_or(60_000)
                });
                let period = Duration::from_nanos(1_000_000_000_000 / refresh_mhz);

                match state.core.loop_handle.insert_source(
                    Timer::from_duration(period),
                    move |_, (), state| {
                        let needs_redraw = state
                            .core
                            .outputs
                            .get_mut(output_id)
                            .is_some_and(|rt| rt.redraw_state.on_vblank());
                        if needs_redraw {
                            let Backend::Winit(wb) = &mut state.backend;
                            wb.graphics.window().request_redraw();
                        }
                        TimeoutAction::Drop
                    },
                ) {
                    Ok(token) => out_rt.redraw_state.mark_waiting_for_estimated_vblank(token),
                    Err(err) => {
                        tracing::warn!(error = %err, "Failed to arm estimated VBlank timer");
                        out_rt.redraw_state = RedrawState::Idle;
                    }
                }
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "OutputDamageTracker failed to render Winit output");
            out_rt.redraw_state = RedrawState::Idle;
        }
    }
}

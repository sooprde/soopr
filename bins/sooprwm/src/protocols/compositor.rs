use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        renderer::{ImportDma, utils::on_commit_buffer_handler},
    },
    desktop::PopupKind,
    reexports::wayland_server::{
        Client, Resource,
        protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, is_sync_subsurface,
        },
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        shm::{ShmHandler, ShmState},
    },
};

use crate::{
    backend::Backend,
    state::{ClientState, State},
};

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

    fn commit(&mut self, surface: &WlSurface) {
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

        if let Some(&win_id) = self.core.surface_to_window.get(&surface.id()) {
            self.handle_toplevel_commit(win_id);
            return;
        }

        if self.core.tracked_layers.contains_key(&surface.id()) {
            self.handle_layer_surface_commit(surface);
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
            self.schedule_all_outputs_redraw();
            return;
        }

        // Unsynchronized subsurface, custom cursor surface, or DnD icon commit.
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

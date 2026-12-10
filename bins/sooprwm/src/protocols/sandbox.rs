//! `wp-security-context-v1` (M3b): marks sandboxed clients (Flatpak, containers) in
//! [`ClientState`] and provides the global filter that hides privileged protocols from them.
//!
//! Privileged globals (filtered with [`client_is_trusted`]): `ext-data-control-v1`,
//! `wlr-data-control-v1`, `zwp-input-method-v2`, `wp-security-context-v1` itself (no nested
//! contexts), `wlr-layer-shell-v1`, `ext-foreign-toplevel-list-v1`, `ext-workspace-v1`,
//! `zwp-virtual-keyboard-v1`, `zwlr-virtual-pointer-v1`, `ext-session-lock-v1`,
//! `ext-output-image-capture-source-v1`, `ext-foreign-toplevel-image-capture-source-v1`,
//! `ext-image-copy-capture-v1`, and `wlr-screencopy-unstable-v1`.

use std::sync::Arc;

use smithay::{
    reexports::wayland_server::Client,
    wayland::security_context::{
        SecurityContext, SecurityContextHandler, SecurityContextListenerSource,
    },
};

use crate::state::{ClientState, State};

/// Global-filter predicate: `true` only for clients that are *not* sandboxed.
///
/// Clients without a [`ClientState`] are denied (fail closed).
#[must_use]
pub fn client_is_trusted(client: &Client) -> bool {
    client_state_is_trusted(client.get_data::<ClientState>())
}

/// Pure core of [`client_is_trusted`]: missing per-client state is denied (fail closed).
#[must_use]
pub fn client_state_is_trusted(state: Option<&ClientState>) -> bool {
    state.is_some_and(|data| !data.is_sandboxed())
}

impl SecurityContextHandler for State {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        // Defence in depth on top of the manager global filter: a client that is itself
        // sandboxed must not be able to register another listener.
        if let Ok(creator) = self
            .core
            .display_handle
            .backend_handle()
            .get_client_data(context.creator_client_id.clone())
            && creator
                .downcast_ref::<ClientState>()
                .is_some_and(ClientState::is_sandboxed)
        {
            tracing::warn!(
                app_id = ?context.app_id,
                "Rejected wp_security_context_v1 registration from an already sandboxed client"
            );
            return;
        }

        tracing::info!(
            sandbox_engine = ?context.sandbox_engine,
            app_id = ?context.app_id,
            instance_id = ?context.instance_id,
            "Registered wp_security_context_v1 listener"
        );

        let inserted =
            self.core
                .loop_handle
                .insert_source(source, move |client_stream, (), state| {
                    let client_state = ClientState {
                        security_context: Some(context.clone()),
                        ..ClientState::default()
                    };
                    if let Err(err) = state
                        .core
                        .display_handle
                        .insert_client(client_stream, Arc::new(client_state))
                    {
                        tracing::warn!(error = %err, "Failed to insert sandboxed Wayland client");
                    }
                });
        if let Err(err) = inserted {
            tracing::error!(error = %err, "Failed to register wp_security_context_v1 listener source");
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay::{reexports::wayland_server::Display, wayland::security_context::SecurityContext};

    use super::client_state_is_trusted;
    use crate::state::{ClientState, State};

    /// Builds a `SecurityContext` whose creator is a real (live) client id.
    fn sandbox_context() -> Result<SecurityContext, String> {
        let display = Display::<State>::new().map_err(|e| e.to_string())?;
        let (server_side, peer) =
            std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
        let creator = display
            .handle()
            .insert_client(server_side, std::sync::Arc::new(ClientState::default()))
            .map_err(|e| e.to_string())?;
        drop(peer);
        Ok(SecurityContext {
            sandbox_engine: Some(String::from("org.flatpak")),
            app_id: Some(String::from("org.example.App")),
            instance_id: Some(String::from("1234")),
            creator_client_id: creator.id(),
        })
    }

    #[test]
    fn regular_client_is_trusted_and_sandboxed_client_is_not() -> Result<(), String> {
        let regular = ClientState::default();
        assert!(!regular.is_sandboxed());
        assert!(regular.security_context.is_none());
        assert!(client_state_is_trusted(Some(&regular)));

        let sandboxed = ClientState {
            security_context: Some(sandbox_context()?),
            ..ClientState::default()
        };
        assert!(sandboxed.is_sandboxed());
        assert!(sandboxed.security_context.is_some());
        assert!(!client_state_is_trusted(Some(&sandboxed)));
        Ok(())
    }

    #[test]
    fn global_filter_sees_real_wayland_clients_correctly() -> Result<(), String> {
        let display = Display::<State>::new().map_err(|e| e.to_string())?;
        let mut dh = display.handle();
        let mut peers = Vec::new();
        let mut connect = |state: ClientState| -> Result<_, String> {
            let (server_side, peer) =
                std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
            peers.push(peer);
            dh.insert_client(server_side, std::sync::Arc::new(state))
                .map_err(|e| e.to_string())
        };

        let regular = connect(ClientState::default())?;
        assert!(super::client_is_trusted(&regular));

        let sandboxed = connect(ClientState {
            security_context: Some(sandbox_context()?),
            ..ClientState::default()
        })?;
        assert!(!super::client_is_trusted(&sandboxed));
        Ok(())
    }

    #[test]
    fn missing_client_state_fails_closed() {
        assert!(!client_state_is_trusted(None));
    }
}

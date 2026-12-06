//! Fullscreen Direct Scanout & Dynamic `VRR_ENABLED` Policy (`02_WM_SPEC.md` §2.4, M4).

use smithay::{
    backend::{
        allocator::gbm::GbmAllocator,
        drm::{
            DrmDeviceFd, VrrSupport,
            compositor::{DrmCompositor, FrameFlags},
            exporter::gbm::GbmFramebufferExporter,
        },
    },
    desktop::utils::OutputPresentationFeedback,
    reexports::drm::control::connector,
};
use soopr_config::VrrPolicy;
use soopr_core::id::WindowId;

use crate::render::DirectScanoutSceneState;

pub type TtyDrmCompositor = DrmCompositor<
    GbmAllocator<DrmDeviceFd>,
    GbmFramebufferExporter<DrmDeviceFd>,
    Option<OutputPresentationFeedback>,
    DrmDeviceFd,
>;

/// Computes the desired KMS `VRR_ENABLED` boolean for an output given global `general.vrr`
/// and the output's active fullscreen candidate (`02_WM_SPEC.md` §2.4 & §4.2).
#[must_use]
pub const fn evaluate_desired_vrr(policy: VrrPolicy, scene: DirectScanoutSceneState) -> bool {
    if scene.fullscreen_window.is_some() && scene.fullscreen_is_focused {
        if let Some(rule_override) = scene.rule_vrr_override {
            return rule_override;
        }
        match policy {
            VrrPolicy::Off => false,
            VrrPolicy::On => true,
            VrrPolicy::OnDemand => scene.scanout_eligible,
        }
    } else {
        matches!(policy, VrrPolicy::On)
    }
}

/// Selects KMS `FrameFlags` for `DrmOutput::render_frame`:
/// - `FrameFlags::DEFAULT` when a fullscreen window satisfies all direct-scanout invariants
///   (zero upper layers, zero popups, zero scratchpad dim, `opacity >= 1.0`), mapping the client's
///   DMA-BUF directly onto the primary hardware plane while keeping the cursor on the cursor plane.
/// - `FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT` during normal tiled/floating composition so the
///   hardware cursor stays tear-free at high refresh rates without redundant overlay test commits.
#[must_use]
pub fn frame_flags_for_scene(
    scene: DirectScanoutSceneState,
    disable_direct_scanout: bool,
) -> FrameFlags {
    if disable_direct_scanout {
        FrameFlags::empty()
    } else if scene.scanout_eligible {
        FrameFlags::DEFAULT
    } else {
        FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
    }
}

/// Synchronizes the CRTC `VRR_ENABLED` property on `compositor` only when hardware supports VRR
/// and the desired state differs from the active state. Returns whether VRR is enabled afterward.
pub fn sync_compositor_vrr(
    compositor: &mut TtyDrmCompositor,
    connector: connector::Handle,
    output_name: &str,
    desired_vrr: bool,
) -> bool {
    let current = compositor.vrr_enabled();
    if current == desired_vrr {
        return current;
    }

    let support = match compositor.vrr_supported(connector) {
        Ok(support) => support,
        Err(err) => {
            tracing::trace!(
                output = %output_name,
                error = %err,
                "Connector does not expose VRR capability"
            );
            return false;
        }
    };

    if matches!(support, VrrSupport::NotSupported) {
        return false;
    }

    match compositor.use_vrr(desired_vrr) {
        Ok(()) => {
            tracing::debug!(
                output = %output_name,
                vrr_enabled = desired_vrr,
                ?support,
                "Updated KMS VRR_ENABLED state"
            );
            desired_vrr
        }
        Err(err) => {
            tracing::warn!(
                output = %output_name,
                desired_vrr,
                error = %err,
                "Failed to update KMS VRR_ENABLED property"
            );
            compositor.vrr_enabled()
        }
    }
}

/// Logs transitions into and out of zero-copy primary KMS plane direct scanout (`04_IMPLEMENTATION_PLAN.md` M4).
pub fn observe_direct_scanout_transition(
    was_active: &mut bool,
    now_active: bool,
    output_name: &str,
    window: Option<WindowId>,
) {
    if *was_active != now_active {
        *was_active = now_active;
        if now_active {
            tracing::debug!(
                output = %output_name,
                ?window,
                "KMS primary plane entered zero-copy fullscreen direct scanout"
            );
        } else {
            tracing::debug!(
                output = %output_name,
                "KMS primary plane returned to GLES composition"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use slotmap::SlotMap;
    use smithay::backend::drm::compositor::FrameFlags;
    use soopr_config::VrrPolicy;
    use soopr_core::id::WindowId;

    use super::{evaluate_desired_vrr, frame_flags_for_scene};
    use crate::render::DirectScanoutSceneState;

    fn sample_window_id() -> Option<WindowId> {
        let mut map: SlotMap<WindowId, ()> = SlotMap::with_key();
        Some(map.insert(()))
    }

    #[test]
    fn vrr_on_demand_enables_only_for_focused_eligible_fullscreen_and_resets_to_off() {
        let win = sample_window_id();
        let active_fs = DirectScanoutSceneState {
            fullscreen_window: win,
            fullscreen_is_focused: true,
            rule_vrr_override: None,
            scanout_eligible: true,
        };
        assert!(evaluate_desired_vrr(VrrPolicy::OnDemand, active_fs));
        assert!(!evaluate_desired_vrr(VrrPolicy::Off, active_fs));
        assert!(evaluate_desired_vrr(VrrPolicy::On, active_fs));

        // Unfocused fullscreen on secondary monitor drops `on-demand` VRR back to false.
        let unfocused_fs = DirectScanoutSceneState {
            fullscreen_is_focused: false,
            ..active_fs
        };
        assert!(!evaluate_desired_vrr(VrrPolicy::OnDemand, unfocused_fs));

        // Occluded by popup/overlay drops `on-demand` VRR unless overridden by window rule.
        let occluded_fs = DirectScanoutSceneState {
            scanout_eligible: false,
            ..active_fs
        };
        assert!(!evaluate_desired_vrr(VrrPolicy::OnDemand, occluded_fs));

        // Explicit window rule `vrr = true` overrides `VrrPolicy::Off` while focused fullscreen;
        // explicit `vrr = false` suppresses `VrrPolicy::On` while focused fullscreen.
        let forced_on = DirectScanoutSceneState {
            rule_vrr_override: Some(true),
            ..occluded_fs
        };
        assert!(evaluate_desired_vrr(VrrPolicy::Off, forced_on));

        let forced_off = DirectScanoutSceneState {
            rule_vrr_override: Some(false),
            ..active_fs
        };
        assert!(!evaluate_desired_vrr(VrrPolicy::On, forced_off));

        // Exiting fullscreen resets `on-demand` VRR to false (`0`), while `VrrPolicy::On` stays true.
        let tiled_scene = DirectScanoutSceneState::default();
        assert!(!evaluate_desired_vrr(VrrPolicy::OnDemand, tiled_scene));
        assert!(evaluate_desired_vrr(VrrPolicy::On, tiled_scene));
    }

    #[test]
    fn frame_flags_enable_primary_scanout_only_when_unoccluded() {
        let eligible = DirectScanoutSceneState {
            fullscreen_window: sample_window_id(),
            fullscreen_is_focused: true,
            rule_vrr_override: None,
            scanout_eligible: true,
        };
        assert_eq!(frame_flags_for_scene(eligible, false), FrameFlags::DEFAULT);
        assert_eq!(frame_flags_for_scene(eligible, true), FrameFlags::empty());

        let composited = DirectScanoutSceneState::default();
        assert_eq!(
            frame_flags_for_scene(composited, false),
            FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        );
    }
}

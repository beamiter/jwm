//! One renderer can drive several DRM masters. Each card retains its own
//! allocator, framebuffers, event source and object/property namespace.
use super::*;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub(super) struct Card {
    pub(super) path: PathBuf,
    pub(super) manager: KmsOutputManager,
    pub(super) exporter: ScanoutExporter,
    pub(super) token: Option<RegistrationToken>,
    pub(super) monotonic: bool,
}

pub(super) struct Cards {
    pub(super) primary: u64,
    pub(super) by_id: BTreeMap<u64, Card>,
    /// Secondary devices to retire outside the frame/event callback.
    pub(super) failed: HashSet<u64>,
    /// Physical removal precedes the connector diff. The survivors may
    /// still need rebasing even when their connectors are unchanged.
    pub(super) heads_removed: bool,
}

impl Cards {
    pub(super) fn device(&self, id: u64) -> &DrmDevice {
        self.by_id[&id].manager.device()
    }

    pub(super) fn ordered_ids(&self) -> Vec<u64> {
        std::iter::once(self.primary)
            .chain(self.by_id.keys().copied().filter(|&id| id != self.primary))
            .collect()
    }

    pub(super) fn reset_outputs(&self, outputs: &[KmsOutputState]) -> Result<(), KmsInitError> {
        for (&id, card) in &self.by_id {
            let (crtcs, connectors): (Vec<_>, Vec<_>) = outputs
                .iter()
                .filter(|o| o.card == id)
                .map(|o| (o.crtc, o.connector))
                .unzip();
            if crtcs.is_empty() {
                continue;
            }
            KmsState::reset_scanout_color_properties(card.manager.device(), &crtcs, &connectors)
                .map_err(|error| {
                    KmsInitError::InitializeOutput(format!(
                        "failed to establish neutral color on {}: {error}",
                        card.path.display()
                    ))
                })?;
        }
        Ok(())
    }
}

pub(super) fn register(
    handle: &KmsHandle,
    id: u64,
    notifier: smithay::backend::drm::DrmDeviceNotifier,
    event_loop: &LoopHandle<'static, crate::backend::wayland::state::JwmWaylandState>,
) -> Result<RegistrationToken, KmsInitError> {
    let weak = Rc::downgrade(handle);
    event_loop
        .insert_source(notifier, move |event, metadata, state| {
            let Some(handle) = weak.upgrade() else { return };
            match event {
                DrmEvent::VBlank(crtc) => {
                    let presented = {
                        let mut kms = handle.borrow_mut();
                        kms.on_vblank(
                            id,
                            crtc,
                            metadata,
                            state.color_manager.as_ref(),
                            state.presentation_generation,
                        );
                        state.scanout_hint = kms.confirmed_scanout().window;
                        kms.take_presented_locked_frames()
                    };
                    for (output_name, epoch) in presented {
                        state.note_locked_frame_presented(&output_name, epoch);
                    }
                }
                DrmEvent::Error(err) => {
                    log::warn!(
                        "{} on card {id}: {err:?}",
                        renderer_ctx("process DRM event")
                    );
                }
            }
        })
        .map_err(|error| {
            KmsInitError::InitializeOutput(format!("failed to register DRM notifier: {error}"))
        })
}

type EventLoop = LoopHandle<'static, crate::backend::wayland::state::JwmWaylandState>;

impl KmsState {
    /// Probe new scanout cards through the seat. An unavailable secondary
    /// must never prevent the compositor from using its render card.
    pub(in super::super) fn join_cards(
        handle: &KmsHandle,
        session: &mut LibSeatSession,
        paths: &std::collections::HashMap<u64, PathBuf>,
        scan: &mut super::super::OutputInventory,
        event_loop: &EventLoop,
    ) {
        let primary = handle.borrow().cards.primary;
        let connected = super::super::output_device_ids(&scan.outputs, &scan.key_to_id);
        for (&id, path) in paths {
            if id == primary
                || !connected.contains(&id)
                || handle.borrow().cards.by_id.contains_key(&id)
            {
                continue;
            }
            let fd = match session.open(
                path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            ) {
                Ok(fd) => DeviceFd::from(fd),
                Err(error) => {
                    log::warn!("[kms] cannot open secondary {}: {error:?}", path.display());
                    continue;
                }
            };
            let opened = (|| -> Result<_, KmsInitError> {
                use smithay::backend::allocator::Modifier;
                use smithay::reexports::drm::{Device as _, DriverCapability};
                let fd = DrmDeviceFd::new(fd.clone());
                let (drm, notifier) =
                    DrmDevice::new(fd.clone(), true).map_err(KmsInitError::DrmInit)?;
                let heads = super::super::scan_card_outputs(id, &drm)
                    .map_err(|error| KmsInitError::InitializeOutput(error.to_string()))?;
                if heads.is_empty() {
                    return Err(KmsInitError::NoConnector);
                }
                let monotonic = drm
                    .get_driver_capability(DriverCapability::MonotonicTimestamp)
                    .is_ok_and(|value| value != 0);
                // Render into a local linear buffer. The scanout GPU imports
                // the foreign DMA-BUF through its GBM framebuffer exporter.
                let gbm = GbmDevice::new(fd).map_err(KmsInitError::GbmInit)?;
                let allocator = GbmAllocator::new(
                    handle.borrow().gbm.clone(),
                    GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT | GbmBufferFlags::LINEAR,
                );
                let exporter = ScanoutExporter::secondary(gbm.clone());
                let formats: FormatSet = handle
                    .borrow()
                    .renderer
                    .egl_context()
                    .dmabuf_render_formats()
                    .iter()
                    .filter(|f| matches!(f.modifier, Modifier::Linear | Modifier::Invalid))
                    .copied()
                    .collect();
                let manager = DrmOutputManager::new(
                    drm,
                    allocator,
                    exporter.clone(),
                    Some(gbm),
                    [Fourcc::Argb8888, Fourcc::Xrgb8888].into_iter(),
                    formats,
                );
                let token = register(handle, id, notifier, event_loop)?;
                Ok((
                    Card {
                        manager,
                        exporter,
                        path: path.clone(),
                        token: Some(token),
                        monotonic,
                    },
                    heads,
                ))
            })();
            match opened {
                Ok((card, heads)) => {
                    scan.replace_card(id, heads);
                    handle.borrow_mut().cards.by_id.insert(id, card);
                }
                Err(error) => {
                    log::warn!("[kms] cannot join {}: {error}", path.display());
                    return_device_to_seat(session, fd);
                }
            }
        }
        scan.scope_to_cards(primary, |id| handle.borrow().cards.by_id.contains_key(&id));
    }

    pub(in super::super) fn join_initial(
        handle: &KmsHandle,
        session: &mut LibSeatSession,
        paths: &std::collections::HashMap<u64, PathBuf>,
        scan: &mut super::super::OutputInventory,
        state: &crate::backend::wayland::state::JwmWaylandState,
        event_loop: EventLoop,
    ) {
        Self::join_cards(handle, session, paths, scan, &event_loop);
        if handle.borrow().cards.by_id.len() > 1
            && let Err(error) = handle.borrow_mut().refresh_connectors(
                &scan.connector_info(),
                &HashSet::new(),
                state,
                event_loop.clone(),
            )
        {
            log::warn!("[kms] secondary output initialization failed: {error}");
        }
        handle
            .borrow_mut()
            .release_unused_cards(session, &event_loop);
    }

    /// A card with no working head must not participate in seat resume or
    /// master recovery. The next hotplug can try a fresh device and formats.
    pub(in super::super) fn release_unused_cards(
        &mut self,
        session: &mut LibSeatSession,
        event_loop: &EventLoop,
    ) {
        let primary = self.cards.primary;
        for id in self.cards.ordered_ids() {
            if id == primary || self.outputs.iter().any(|out| out.card == id) {
                continue;
            }
            let mut card = self.cards.by_id.remove(&id).unwrap();
            if let Some(token) = card.token.take() {
                event_loop.remove(token);
            }
            let device = card.manager.device().device_fd().device_fd();
            drop(card);
            return_device_to_seat(session, device);
        }
    }

    pub(in super::super) fn has_failed_cards(&self) -> bool {
        !self.cards.failed.is_empty()
    }

    pub(in super::super) fn remove_failed_cards(
        &mut self,
        state: &crate::backend::wayland::state::JwmWaylandState,
        event_loop: &EventLoop,
        retired: &mut Vec<DeviceFd>,
    ) -> HashSet<u64> {
        let failed = std::mem::take(&mut self.cards.failed);
        for &id in &failed {
            self.remove_card(id, state, event_loop, retired);
        }
        failed
    }

    pub(in super::super) fn unregister_cards(
        &mut self,
        event_loop: &EventLoop,
        retired: &mut Vec<DeviceFd>,
    ) {
        for card in self.cards.by_id.values_mut() {
            if let Some(token) = card.token.take() {
                event_loop.remove(token);
            }
            retired.push(card.manager.device().device_fd().device_fd());
        }
    }

    /// A removed card may be replaced with the same dev_t and CRTC IDs.
    /// Retire its notifier and surfaces before a replacement is admitted.
    pub(in super::super) fn remove_card(
        &mut self,
        id: u64,
        state: &crate::backend::wayland::state::JwmWaylandState,
        event_loop: &EventLoop,
        retired: &mut Vec<DeviceFd>,
    ) {
        if id == self.cards.primary || !self.cards.by_id.contains_key(&id) {
            return;
        }
        if self.outputs.iter().any(|out| out.card == id) {
            if self.outputs.iter().all(|out| !out.drm_mode_uncertain) {
                self.layouts.remember(
                    self.outputs
                        .iter()
                        .map(kms_layout::Head::from_output)
                        .collect(),
                );
            }
            self.cards.heads_removed = true;
            self.invalidate_output_set();
            self.withdraw_surface_membership(state, |out| out.card == id);
            let retired: Vec<_> = self.outputs.extract_if(.., |out| out.card == id).collect();
            Self::release_output_colors(&self.cards, &retired, self.owns_scanout_color_state);
            for out in &mut self.outputs {
                out.desktop_damage.invalidate();
                out.redraw.deferred = false;
            }
        }
        if let Some(mut card) = self.cards.by_id.remove(&id) {
            if let Some(token) = card.token.take() {
                event_loop.remove(token);
            }
            retired.push(card.manager.device().device_fd().device_fd());
        }
    }
}

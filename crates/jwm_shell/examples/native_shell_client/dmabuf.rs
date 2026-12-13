//! An opt-in producer for the private Linux KMS fixture. Allocate three
//! linear XRGB buffers on its explicit DRM node, without taking master or
//! modesetting. Never write to a buffer after handing it to the compositor.
use super::{Client, event_log};
use anyhow::{Context, Result, ensure};
use drm::buffer::{Buffer, DrmFourcc, DrmModifier};
use drm::control::Device as ControlDevice;
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    globals::GlobalList,
    protocol::{wl_buffer, wl_surface::WlSurface},
};
use wayland_protocols::wp::{
    linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{Flags, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
    },
    presentation_time::client::{wp_presentation::WpPresentation, wp_presentation_feedback},
};

struct Card(File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl drm::Device for Card {}
impl ControlDevice for Card {}

struct Busy(AtomicBool);

const ROTATING: usize = 3;

pub(super) struct Producer {
    card: Card,
    global: ZwpLinuxDmabufV1,
    clock: WpPresentation,
    modifier: Option<u64>,
    buffers: Vec<wl_buffer::WlBuffer>,
    size: (u32, u32),
    next: usize,
    sent: u32,
    limit: u32,
    pause: Option<u32>,
    waiting: bool,
}

impl Producer {
    pub(super) fn new(
        path: &str,
        limit: u32,
        pause: Option<u32>,
        globals: &GlobalList,
        qh: &QueueHandle<Client>,
    ) -> Result<Self> {
        ensure!((1..=10000).contains(&limit), "invalid probe frame count");
        ensure!(
            pause.is_none_or(|n| (1..limit).contains(&n)),
            "invalid probe pause"
        );
        Ok(Self {
            card: Card(File::options().read(true).write(true).open(path)?),
            global: globals.bind(qh, 3..=3, ())?,
            clock: globals.bind(qh, 1..=1, ())?,
            modifier: None,
            buffers: Vec::new(),
            size: (0, 0),
            next: 0,
            sent: 0,
            limit,
            pause,
            waiting: false,
        })
    }

    fn allocate(&self, qh: &QueueHandle<Client>, pixel: [u8; 4]) -> Result<wl_buffer::WlBuffer> {
        let modifier = self
            .modifier
            .context("missing advertised linear XRGB8888 format")?;
        let format = DrmFourcc::Xrgb8888;
        let mut dumb = self.card.create_dumb_buffer(self.size, format, 32)?;
        let pitch = dumb.pitch();
        let prime = (|| -> Result<_> {
            let mut mapped = self.card.map_dumb_buffer(&mut dumb)?;
            for target in mapped.chunks_exact_mut(4) {
                target.copy_from_slice(&pixel);
            }
            drop(mapped);
            Ok(self
                .card
                .buffer_to_prime_fd(dumb.handle(), libc::O_CLOEXEC as u32)?)
        })();
        // PRIME owns the storage independently of this local GEM handle.
        self.card.destroy_dumb_buffer(dumb)?;
        let prime = prime?;
        let params = self.global.create_params(qh, ());
        params.add(
            prime.as_fd(),
            0,
            0,
            pitch,
            (modifier >> 32) as u32,
            modifier as u32,
        );
        let buffer = params.create_immed(
            self.size.0 as i32,
            self.size.1 as i32,
            format as u32,
            Flags::empty(),
            qh,
            Busy(AtomicBool::new(false)),
        );
        params.destroy();
        Ok(buffer)
    }

    pub(super) fn configure(
        &mut self,
        surface: &WlSurface,
        qh: &QueueHandle<Client>,
        size: (u32, u32),
        pixel: [u8; 4],
    ) -> Result<()> {
        if self.size != size {
            for old in self.buffers.drain(..) {
                old.destroy();
            }
            self.size = size;
            // Reserve a fourth color used only on the last commit. Even
            // an older image exactly one rotation behind must fail readback.
            for slot in 0..=ROTATING {
                let mut color = pixel;
                color[1] ^= slot as u8 * 32;
                self.buffers.push(self.allocate(qh, color)?);
            }
            self.next = 0;
        }
        if !self.waiting {
            self.frame(surface, qh)?;
        }
        Ok(())
    }

    pub(super) fn frame(&mut self, surface: &WlSurface, qh: &QueueHandle<Client>) -> Result<()> {
        self.waiting = false;
        if self.sent == self.limit {
            return Ok(());
        }
        if self.pause == Some(self.sent) {
            self.pause = None;
            event_log(&format!("paused {}", self.sent));
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            ensure!(line.trim() == "go", "DMA-BUF probe lost its resume barrier");
        }
        for _ in 0..ROTATING {
            let slot = if self.sent + 1 == self.limit {
                ROTATING
            } else {
                self.next
            };
            let buffer = &self.buffers[slot];
            self.next = (self.next + 1) % ROTATING;
            if buffer
                .data::<Busy>()
                .unwrap()
                .0
                .swap(true, Ordering::AcqRel)
            {
                continue;
            }
            self.sent += 1;
            surface.attach(Some(buffer), 0, 0);
            surface.damage_buffer(0, 0, self.size.0 as i32, self.size.1 as i32);
            self.clock.feedback(surface, qh, self.sent);
            if self.sent < self.limit {
                surface.frame(qh, surface.clone());
                self.waiting = true;
            }
            surface.commit();
            event_log(&format!(
                "dma_commit {} {} {} {slot}",
                self.sent, self.size.0, self.size.1
            ));
            return Ok(());
        }
        anyhow::bail!("all three DMA-BUFs remained busy after a frame callback")
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for Client {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_dmabuf_v1::Event::Modifier {
            format,
            modifier_hi,
            modifier_lo,
        } = event
            && format == DrmFourcc::Xrgb8888 as u32
            && let Some(producer) = state.producer.as_mut()
        {
            let modifier = (u64::from(modifier_hi) << 32) | u64::from(modifier_lo);
            if modifier == u64::from(DrmModifier::Linear)
                || (modifier == u64::from(DrmModifier::Invalid) && producer.modifier.is_none())
            {
                producer.modifier = Some(modifier);
            }
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, Busy> for Client {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        busy: &Busy,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            busy.0.store(false, Ordering::Release);
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, u32> for Client {
    fn event(
        _: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented { flags, .. } => {
                event_log(&format!("dma_presented {id} {}", u32::from(flags)));
            }
            wp_presentation_feedback::Event::Discarded => event_log(&format!("dma_discarded {id}")),
            _ => {}
        }
    }
}

delegate_noop!(Client: ignore ZwpLinuxBufferParamsV1);
delegate_noop!(Client: ignore WpPresentation);

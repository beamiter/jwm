use crate::backend::error::BackendError;
use crate::backend::x11::wm::batch::{BatchCounters, WindowSnapshot};
use std::collections::HashMap;
use xcb::{Xid, XidNew, x};

/// X11 request batching tuned for an `xcb::Connection`.
///
/// The batching policy (thresholds, timing, load adaptation) lives in the
/// shared, transport-neutral [`BatchCounters`]; this wrapper only performs
/// the xcb-specific `conn.flush()`.
#[derive(Clone, Default)]
pub struct XcbRequestBatcher {
    counters: BatchCounters,
}

impl XcbRequestBatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_op(&self, conn: &xcb::Connection) -> Result<(), BackendError> {
        if self.counters.note_op() {
            self.do_flush(conn)?;
        }
        Ok(())
    }

    pub fn flush(&self, conn: &xcb::Connection) -> Result<(), BackendError> {
        self.do_flush(conn)
    }

    fn do_flush(&self, conn: &xcb::Connection) -> Result<(), BackendError> {
        conn.flush()
            .map_err(|e| BackendError::Message(format!("xcb flush failed: {e}")))?;
        self.counters.on_flushed();
        Ok(())
    }

    pub fn pending_count(&self) -> u32 {
        self.counters.pending_count()
    }

    pub fn adjust_thresholds(&self, load: u32) {
        self.counters.adjust_thresholds(load);
    }

    pub fn system_load(&self) -> u32 {
        self.counters.system_load()
    }
}

/// Pipeline geometry and attributes together for compositor registration.
/// A failed window reply must not discard the other windows in the batch.
pub(crate) fn compositor_window_snapshots(
    conn: &xcb::Connection,
    windows: impl ExactSizeIterator<Item = u32>,
) -> Result<HashMap<u32, WindowSnapshot>, BackendError> {
    let mut cookies = Vec::with_capacity(windows.len());
    for window in windows {
        let window = x::Window::new(window);
        let geometry = conn.send_request(&x::GetGeometry {
            drawable: x::Drawable::Window(window),
        });
        let attributes = conn.send_request(&x::GetWindowAttributes { window });
        cookies.push((window.resource_id(), geometry, attributes));
    }
    conn.flush()
        .map_err(|error| BackendError::Message(format!("xcb flush failed: {error}")))?;
    let mut snapshots = HashMap::with_capacity(cookies.len());
    for (window, geometry, attributes) in cookies {
        let geometry = conn.wait_for_reply(geometry);
        let override_redirect = conn
            .wait_for_reply(attributes)
            .ok()
            .map(|reply| reply.override_redirect());
        match geometry {
            Ok(reply) => {
                snapshots.insert(
                    window,
                    WindowSnapshot {
                        geometry: (reply.x(), reply.y(), reply.width(), reply.height()),
                        override_redirect,
                    },
                );
            }
            Err(error) => log::debug!("Failed to snapshot window 0x{window:x}: {error}"),
        }
    }
    Ok(snapshots)
}

pub struct BatchedGeometryRequest<'a> {
    conn: &'a xcb::Connection,
    windows: Vec<x::Window>,
}

impl<'a> BatchedGeometryRequest<'a> {
    pub fn new(conn: &'a xcb::Connection) -> Self {
        Self {
            conn,
            windows: Vec::new(),
        }
    }

    pub fn queue_geometry(&mut self, window: u32) {
        self.windows.push(x::Window::new(window));
    }

    pub fn flush_and_collect(self) -> Result<HashMap<u32, (i16, i16, u16, u16)>, BackendError> {
        let mut cookies = Vec::with_capacity(self.windows.len());

        for window in &self.windows {
            let cookie = self.conn.send_request(&x::GetGeometry {
                drawable: x::Drawable::Window(*window),
            });
            cookies.push((*window, cookie));
        }

        self.conn
            .flush()
            .map_err(|e| BackendError::Message(format!("xcb flush failed: {e}")))?;

        let mut results = HashMap::new();
        for (window, cookie) in cookies {
            match self.conn.wait_for_reply(cookie) {
                Ok(reply) => {
                    results.insert(
                        window.resource_id(),
                        (reply.x(), reply.y(), reply.width(), reply.height()),
                    );
                }
                Err(e) => {
                    log::debug!(
                        "Failed to get geometry for window 0x{:x}: {}",
                        window.resource_id(),
                        e
                    );
                }
            }
        }

        Ok(results)
    }

    pub fn pending_count(&self) -> usize {
        self.windows.len()
    }
}

type PropertyKey = (u32, u32);

#[derive(Clone, Copy)]
pub struct PropertyQuery {
    pub window: u32,
    pub atom: u32,
    pub prop_type: u32,
    pub max_len: u32,
}

pub struct BatchedPropertyRequest<'a> {
    conn: &'a xcb::Connection,
    queries: Vec<PropertyQuery>,
}

impl<'a> BatchedPropertyRequest<'a> {
    pub fn new(conn: &'a xcb::Connection) -> Self {
        Self {
            conn,
            queries: Vec::new(),
        }
    }

    pub fn queue_property(&mut self, window: u32, atom: u32, prop_type: u32, max_len: u32) {
        self.queries.push(PropertyQuery {
            window,
            atom,
            prop_type,
            max_len,
        });
    }

    pub fn flush_and_collect(self) -> Result<HashMap<PropertyKey, Vec<u8>>, BackendError> {
        let mut cookies = Vec::with_capacity(self.queries.len());

        for query in &self.queries {
            let window = x::Window::new(query.window);
            let atom = x::Atom::new(query.atom);
            let prop_type = x::Atom::new(query.prop_type);
            let cookie = self.conn.send_request(&x::GetProperty {
                delete: false,
                window,
                property: atom,
                r#type: prop_type,
                long_offset: 0,
                long_length: query.max_len,
            });
            cookies.push(((query.window, query.atom), cookie));
        }

        self.conn
            .flush()
            .map_err(|e| BackendError::Message(format!("xcb flush failed: {e}")))?;

        let mut results = HashMap::new();
        for (key, cookie) in cookies {
            match self.conn.wait_for_reply(cookie) {
                Ok(reply) => {
                    if let Some(bytes) = property_reply_bytes(&reply) {
                        results.insert(key, bytes);
                    }
                }
                Err(e) => {
                    log::debug!(
                        "Failed to get property for window 0x{:x} atom {}: {}",
                        key.0,
                        key.1,
                        e
                    );
                }
            }
        }

        Ok(results)
    }

    pub fn pending_count(&self) -> usize {
        self.queries.len()
    }
}

// XCB enforces the typed accessor's format at runtime. Preserve the same
// native-endian byte representation as x11rb for all legal X11 formats.
fn property_reply_bytes(reply: &x::GetPropertyReply) -> Option<Vec<u8>> {
    match reply.format() {
        0 => Some(Vec::new()),
        8 => Some(reply.value::<u8>().to_vec()),
        16 => Some(
            reply
                .value::<u16>()
                .iter()
                .flat_map(|value| value.to_ne_bytes())
                .collect(),
        ),
        32 => Some(
            reply
                .value::<u32>()
                .iter()
                .flat_map(|value| value.to_ne_bytes())
                .collect(),
        ),
        _ => None,
    }
}

pub struct BatchedAttributesRequest<'a> {
    conn: &'a xcb::Connection,
    windows: Vec<x::Window>,
}

impl<'a> BatchedAttributesRequest<'a> {
    pub fn new(conn: &'a xcb::Connection) -> Self {
        Self {
            conn,
            windows: Vec::new(),
        }
    }

    pub fn queue_attributes(&mut self, window: u32) {
        self.windows.push(x::Window::new(window));
    }

    pub fn flush_and_collect(
        self,
    ) -> Result<HashMap<u32, x::GetWindowAttributesReply>, BackendError> {
        let mut cookies = Vec::with_capacity(self.windows.len());

        for window in &self.windows {
            let cookie = self
                .conn
                .send_request(&x::GetWindowAttributes { window: *window });
            cookies.push((*window, cookie));
        }

        self.conn
            .flush()
            .map_err(|e| BackendError::Message(format!("xcb flush failed: {e}")))?;

        let mut results = HashMap::new();
        for (window, cookie) in cookies {
            match self.conn.wait_for_reply(cookie) {
                Ok(reply) => {
                    results.insert(window.resource_id(), reply);
                }
                Err(e) => {
                    log::debug!(
                        "Failed to get attributes for window 0x{:x}: {}",
                        window.resource_id(),
                        e
                    );
                }
            }
        }

        Ok(results)
    }

    pub fn pending_count(&self) -> usize {
        self.windows.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_batcher_creation() {
        let batcher = XcbRequestBatcher::new();
        assert_eq!(batcher.pending_count(), 0);
        assert_eq!(batcher.system_load(), 50);
    }

    #[test]
    fn test_adjust_thresholds_records_load() {
        let batcher = XcbRequestBatcher::new();
        batcher.adjust_thresholds(85);
        assert_eq!(batcher.system_load(), 85);
    }
    #[test]
    fn test_geometry_batch_pending_count() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, _) = xcb::Connection::connect(Some(x11.name())).unwrap();
        let mut batch = BatchedGeometryRequest::new(&conn);
        batch.queue_geometry(1);
        batch.queue_geometry(2);
        assert_eq!(batch.pending_count(), 2);
    }
}

#[cfg(test)]
mod property_format_tests {
    use super::*;
    use xcb::Reply;

    fn reply(format: u8, payload: &[u8]) -> x::GetPropertyReply {
        let padded = payload.len().div_ceil(4) * 4;
        // SAFETY: calloc supplies aligned storage owned by this synthetic XCB
        // reply. Header lengths match the complete payload; Reply::drop uses
        // free, exactly as for a real libxcb reply. No server is contacted.
        unsafe {
            let raw = libc::calloc(1, 32 + padded).cast::<u8>();
            assert!(!raw.is_null());
            *raw = 1;
            *raw.add(1) = format;
            raw.add(4).cast::<u32>().write((padded / 4) as u32);
            raw.add(16).cast::<u32>().write(if format == 0 {
                0
            } else {
                (payload.len() / (format as usize / 8)) as u32
            });
            std::ptr::copy_nonoverlapping(payload.as_ptr(), raw.add(32), payload.len());
            x::GetPropertyReply::from_raw(raw)
        }
    }

    #[test]
    fn property_bytes_accept_all_x11_element_widths() {
        assert_eq!(property_reply_bytes(&reply(0, &[])), Some(vec![]));
        for (format, bytes) in [
            (8, vec![1, 2, 3]),
            (16, [1_u16.to_ne_bytes(), 0x1234_u16.to_ne_bytes()].concat()),
            (
                32,
                [1_u32.to_ne_bytes(), 0x12345678_u32.to_ne_bytes()].concat(),
            ),
        ] {
            assert_eq!(property_reply_bytes(&reply(format, &bytes)), Some(bytes));
        }
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn compositor_snapshots_preserve_geometry_attributes_and_partial_failures() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = xcb::Connection::connect(Some(x11.name())).unwrap();
        let screen = conn.get_setup().roots().nth(screen as usize).unwrap();
        let root = screen.root();
        let mut windows = Vec::new();
        for override_redirect in [false, true] {
            let window: x::Window = conn.generate_id();
            conn.send_and_check_request(&x::CreateWindow {
                depth: x::COPY_FROM_PARENT as u8,
                wid: window,
                parent: root,
                x: 12,
                y: 34,
                width: 120,
                height: 80,
                border_width: 0,
                class: x::WindowClass::InputOutput,
                visual: 0,
                value_list: &[x::Cw::OverrideRedirect(override_redirect)],
            })
            .unwrap();
            windows.push(window.resource_id());
        }
        let pixmap: x::Pixmap = conn.generate_id();
        conn.send_and_check_request(&x::CreatePixmap {
            depth: screen.root_depth(),
            pid: pixmap,
            drawable: x::Drawable::Window(root),
            width: 16,
            height: 24,
        })
        .unwrap();
        let destroyed: x::Window = conn.generate_id();
        let snapshots = compositor_window_snapshots(
            &conn,
            [
                windows[0],
                destroyed.resource_id(),
                pixmap.resource_id(),
                windows[1],
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(snapshots.len(), 3);
        for (&window, expected) in windows.iter().zip([false, true]) {
            let snapshot = &snapshots[&window];
            assert_eq!(snapshot.geometry, (12, 34, 120, 80));
            assert_eq!(snapshot.override_redirect, Some(expected));
        }
        assert_eq!(snapshots[&pixmap.resource_id()].geometry, (0, 0, 16, 24));
        assert_eq!(snapshots[&pixmap.resource_id()].override_redirect, None);
        assert!(!snapshots.contains_key(&destroyed.resource_id()));
        assert!(
            compositor_window_snapshots(&conn, std::iter::empty())
                .unwrap()
                .is_empty()
        );
    }
}

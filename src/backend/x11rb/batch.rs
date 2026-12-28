use crate::backend::error::BackendError;
use crate::backend::x11::wm::batch::{
    BatchCounters, MetadataAtoms, REGISTRATION_BATCH_WINDOWS, WindowMetadata, WindowSnapshot,
};
use std::collections::HashMap;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;

/// Batches X11 requests and flushes intelligently.
///
/// The batching policy (thresholds, timing, load adaptation) lives in the
/// shared, transport-neutral [`BatchCounters`]; this wrapper only performs
/// the x11rb-specific `conn.flush()`.
#[derive(Clone, Default)]
pub struct X11RequestBatcher {
    counters: BatchCounters,
}

impl X11RequestBatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an operation and maybe flush.
    pub fn mark_op<C: Connection>(&self, conn: &C) -> Result<(), BackendError> {
        if self.counters.note_op() {
            self.do_flush(conn)?;
        }
        Ok(())
    }

    /// Force a flush.
    pub fn flush<C: Connection>(&self, conn: &C) -> Result<(), BackendError> {
        self.do_flush(conn)
    }

    fn do_flush<C: Connection>(&self, conn: &C) -> Result<(), BackendError> {
        conn.flush()?;
        self.counters.on_flushed();
        Ok(())
    }

    /// Get pending operations count (for debugging).
    #[allow(dead_code)]
    pub fn pending_count(&self) -> u32 {
        self.counters.pending_count()
    }

    /// Adjust batch thresholds based on system load (0-100).
    pub fn adjust_thresholds(&self, load: u32) {
        self.counters.adjust_thresholds(load);
    }

    /// Get current system load estimate.
    pub fn system_load(&self) -> u32 {
        self.counters.system_load()
    }
}

/// Pipeline all registration queries in bounded batches before collecting replies.
pub(crate) fn compositor_registration_snapshots<C: Connection>(
    conn: &C,
    mut windows: impl ExactSizeIterator<Item = u32>,
    atoms: MetadataAtoms<u32>,
) -> Result<HashMap<u32, WindowSnapshot>, BackendError> {
    let mut snapshots = HashMap::with_capacity(windows.len());
    for _ in 0..windows.len().div_ceil(REGISTRATION_BATCH_WINDOWS) {
        let mut cookies = Vec::with_capacity(windows.len().min(REGISTRATION_BATCH_WINDOWS));
        for window in windows.by_ref().take(REGISTRATION_BATCH_WINDOWS) {
            let geometry = conn.get_geometry(window)?;
            let attributes = conn.get_window_attributes(window)?;
            let metadata = [
                conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)?,
                conn.get_property(
                    false,
                    window,
                    atoms.bypass_compositor,
                    AtomEnum::CARDINAL,
                    0,
                    1,
                )?,
                conn.get_property(false, window, atoms.frame_extents, AtomEnum::CARDINAL, 0, 4)?,
                conn.get_property(
                    false,
                    window,
                    atoms.state,
                    AtomEnum::ATOM,
                    0,
                    super::backend::SNAPSHOT_STATE_LIMIT,
                )?,
            ];
            cookies.push((window, geometry, attributes, metadata));
        }
        conn.flush()?;
        for (window, geometry, attributes, metadata) in cookies {
            let geometry = geometry.reply();
            let override_redirect = attributes.reply().ok().map(|reply| reply.override_redirect);
            let [class, bypass, extents, state] = metadata;
            let metadata = {
                let class = class.reply().ok().map(|reply| {
                    if reply.type_ == u32::from(AtomEnum::STRING) && reply.format == 8 {
                        crate::backend::x11::wm::parse_wm_class(&reply.value).1
                    } else {
                        String::new()
                    }
                });
                let bypass_compositor = bypass
                    .reply()
                    .ok()
                    .map(|reply| reply.value32().and_then(|mut words| words.next()));
                let frame_extents = extents.reply().ok().map(|reply| {
                    let mut words = reply.value32()?;
                    Some([words.next()?, words.next()?, words.next()?, words.next()?])
                });
                let fullscreen = state
                    .reply()
                    .ok()
                    .map(|reply| super::backend::snapshot_fullscreen(&reply, atoms.fullscreen));
                WindowMetadata {
                    class,
                    bypass_compositor,
                    frame_extents,
                    fullscreen,
                }
            };
            match geometry {
                Ok(reply) => {
                    snapshots.insert(
                        window,
                        WindowSnapshot {
                            geometry: (reply.x, reply.y, reply.width, reply.height),
                            override_redirect,
                            metadata,
                        },
                    );
                }
                Err(error) => log::debug!("Failed to snapshot window 0x{window:x}: {error}"),
            }
        }
    }
    Ok(snapshots)
}

// ===============================================================
// Batch Geometry Requests - Query multiple window geometries in one round-trip
// ===============================================================

/// Batched geometry request handler
/// This uses a different approach: queue windows, then send all requests and collect replies
pub struct BatchedGeometryRequest<'a, C: Connection> {
    conn: &'a C,
    windows: Vec<u32>,
}

impl<'a, C: Connection> BatchedGeometryRequest<'a, C> {
    pub fn new(conn: &'a C) -> Self {
        Self {
            conn,
            windows: Vec::new(),
        }
    }

    /// Queue a geometry request for a window
    pub fn queue_geometry(&mut self, window: u32) {
        self.windows.push(window);
    }

    /// Send all requests and collect results
    /// Returns map of window -> (x, y, width, height)
    pub fn flush_and_collect(self) -> Result<HashMap<u32, (i16, i16, u16, u16)>, BackendError> {
        let mut cookies = Vec::with_capacity(self.windows.len());

        // Send all requests
        for &window in &self.windows {
            cookies.push((window, self.conn.get_geometry(window)?));
        }

        // Flush to send all requests at once
        self.conn.flush()?;

        // Collect all replies
        let mut results = HashMap::new();
        for (window, cookie) in cookies {
            match cookie.reply() {
                Ok(reply) => {
                    results.insert(window, (reply.x, reply.y, reply.width, reply.height));
                }
                Err(e) => {
                    log::debug!("Failed to get geometry for window 0x{:x}: {}", window, e);
                }
            }
        }
        Ok(results)
    }

    /// Get number of pending requests
    pub fn pending_count(&self) -> usize {
        self.windows.len()
    }
}

// ===============================================================
// Batch Property Requests - Query multiple window properties in one round-trip
// ===============================================================

type PropertyKey = (u32, Atom); // (window, atom)

#[derive(Clone, Copy)]
pub struct PropertyQuery {
    pub window: u32,
    pub atom: Atom,
    pub prop_type: Atom,
    pub max_len: u32,
}

/// Batched property request handler
pub struct BatchedPropertyRequest<'a, C: Connection> {
    conn: &'a C,
    queries: Vec<PropertyQuery>,
}

impl<'a, C: Connection> BatchedPropertyRequest<'a, C> {
    pub fn new(conn: &'a C) -> Self {
        Self {
            conn,
            queries: Vec::new(),
        }
    }

    /// Queue a property request for a window
    pub fn queue_property(&mut self, window: u32, atom: Atom, prop_type: Atom, max_len: u32) {
        self.queries.push(PropertyQuery {
            window,
            atom,
            prop_type,
            max_len,
        });
    }

    /// Send all requests and collect results
    /// Returns map of (window, atom) -> property value bytes
    pub fn flush_and_collect(self) -> Result<HashMap<PropertyKey, Vec<u8>>, BackendError> {
        let mut cookies = Vec::with_capacity(self.queries.len());

        // Send all requests
        for query in &self.queries {
            let cookie = self.conn.get_property(
                false,
                query.window,
                query.atom,
                query.prop_type,
                0,
                query.max_len,
            )?;
            cookies.push(((query.window, query.atom), cookie));
        }

        // Flush to send all at once
        self.conn.flush()?;

        // Collect all replies
        let mut results = HashMap::new();
        for (key, cookie) in cookies {
            match cookie.reply() {
                Ok(reply) => {
                    results.insert(key, reply.value);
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

    /// Get number of pending requests
    pub fn pending_count(&self) -> usize {
        self.queries.len()
    }
}

// ===============================================================
// Batch Window Attributes - Query multiple window attributes in one round-trip
// ===============================================================

pub struct BatchedAttributesRequest<'a, C: Connection> {
    conn: &'a C,
    windows: Vec<u32>,
}

impl<'a, C: Connection> BatchedAttributesRequest<'a, C> {
    pub fn new(conn: &'a C) -> Self {
        Self {
            conn,
            windows: Vec::new(),
        }
    }

    /// Queue a window attributes request
    pub fn queue_attributes(&mut self, window: u32) {
        self.windows.push(window);
    }

    /// Send all requests and collect results
    pub fn flush_and_collect(self) -> Result<HashMap<u32, GetWindowAttributesReply>, BackendError> {
        let mut cookies = Vec::with_capacity(self.windows.len());

        // Send all requests
        for &window in &self.windows {
            cookies.push((window, self.conn.get_window_attributes(window)?));
        }

        // Flush to send all at once
        self.conn.flush()?;

        // Collect all replies
        let mut results = HashMap::new();
        for (window, cookie) in cookies {
            match cookie.reply() {
                Ok(reply) => {
                    results.insert(window, reply);
                }
                Err(e) => {
                    log::debug!("Failed to get attributes for window 0x{:x}: {}", window, e);
                }
            }
        }
        Ok(results)
    }

    /// Get number of pending requests
    pub fn pending_count(&self) -> usize {
        self.windows.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The batching *policy* (thresholds, timing, load bands, shared clone
    // state) is tested once in `backend::x11::wm::batch`. These cover the
    // x11rb wrapper delegating through the shared counters.

    #[test]
    fn wrapper_starts_empty_with_a_neutral_load() {
        let batcher = X11RequestBatcher::new();
        assert_eq!(batcher.pending_count(), 0);
        assert_eq!(batcher.system_load(), 50);
    }

    #[test]
    fn load_adjustment_is_reflected_through_the_wrapper() {
        let batcher = X11RequestBatcher::new();
        batcher.adjust_thresholds(85);
        assert_eq!(batcher.system_load(), 85);
        batcher.adjust_thresholds(150);
        assert_eq!(batcher.system_load(), 100, "load is clamped to 100");
    }

    #[test]
    fn default_matches_new() {
        let batcher = X11RequestBatcher::default();
        assert_eq!(batcher.pending_count(), 0);
        assert_eq!(batcher.system_load(), 50);
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn compositor_snapshots_preserve_geometry_attributes_and_partial_failures() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = x11rb::connect(Some(x11.name())).unwrap();
        let root = conn.setup().roots[screen].root;
        let atom = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let atoms = MetadataAtoms {
            bypass_compositor: atom(b"_NET_WM_BYPASS_COMPOSITOR"),
            frame_extents: atom(b"_GTK_FRAME_EXTENTS"),
            state: atom(b"_NET_WM_STATE"),
            fullscreen: atom(b"_NET_WM_STATE_FULLSCREEN"),
        };
        let mut windows = Vec::new();
        for override_redirect in [false, true] {
            let window = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                12,
                34,
                120,
                80,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().override_redirect(u32::from(override_redirect)),
            )
            .unwrap()
            .check()
            .unwrap();
            windows.push(window);
        }
        // A pixmap has readable geometry and no window attributes. Keep its
        // geometry so the caller can independently retry missing metadata.
        let pixmap = conn.generate_id().unwrap();
        conn.create_pixmap(conn.setup().roots[screen].root_depth, pixmap, root, 16, 24)
            .unwrap()
            .check()
            .unwrap();
        let destroyed = conn.generate_id().unwrap();
        let snapshots = compositor_registration_snapshots(
            &conn,
            [windows[0], destroyed, pixmap, windows[1]].into_iter(),
            atoms,
        )
        .unwrap();
        assert_eq!(snapshots.len(), 3);
        for (&window, expected) in windows.iter().zip([false, true]) {
            let snapshot = &snapshots[&window];
            assert_eq!(snapshot.geometry, (12, 34, 120, 80));
            assert_eq!(snapshot.override_redirect, Some(expected));
        }
        assert_eq!(snapshots[&pixmap].geometry, (0, 0, 16, 24));
        assert_eq!(snapshots[&pixmap].override_redirect, None);
        assert!(!snapshots.contains_key(&destroyed));
        assert!(
            compositor_registration_snapshots(&conn, std::iter::empty(), atoms)
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(test)]
mod registration_tests {
    use super::*;
    use crate::backend::x11::wm::batch::registration_fixture;
    use x11rb::wrapper::ConnectionExt as _;

    #[test]
    fn compositor_registration_batches_metadata_with_bounded_state() {
        let x11 = crate::backend::clipboard_offer::IsolatedXvfb::acquire();
        let (conn, screen) = x11rb::connect(Some(x11.name())).unwrap();
        let root = conn.setup().roots[screen].root;
        let atom = |name: &[u8]| conn.intern_atom(false, name).unwrap().reply().unwrap().atom;
        let atoms = MetadataAtoms {
            bypass_compositor: atom(b"_NET_WM_BYPASS_COMPOSITOR"),
            frame_extents: atom(b"_GTK_FRAME_EXTENTS"),
            state: atom(b"_NET_WM_STATE"),
            fullscreen: atom(b"_NET_WM_STATE_FULLSCREEN"),
        };
        let mut windows = Vec::new();
        for index in 0..REGISTRATION_BATCH_WINDOWS + 3 {
            let window = conn.generate_id().unwrap();
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                2,
                3,
                40,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
            windows.push(window);
            registration_fixture::populate(
                index,
                super::super::backend::SNAPSHOT_STATE_LIMIT,
                atoms.fullscreen,
                |property, ty, data| {
                    conn.change_property8(
                        PropMode::REPLACE,
                        window,
                        atom(property),
                        atom(ty),
                        data,
                    )
                    .unwrap();
                },
                |property, ty, data| {
                    conn.change_property32(
                        PropMode::REPLACE,
                        window,
                        atom(property),
                        atom(ty),
                        data,
                    )
                    .unwrap();
                },
            );
        }
        let snapshots =
            compositor_registration_snapshots(&conn, windows.iter().copied(), atoms).unwrap();
        registration_fixture::assert_snapshots(&snapshots, &windows);
        let pixmap = conn.generate_id().unwrap();
        conn.create_pixmap(conn.setup().roots[screen].root_depth, pixmap, root, 4, 4)
            .unwrap()
            .check()
            .unwrap();
        let snapshots =
            compositor_registration_snapshots(&conn, [pixmap].into_iter(), atoms).unwrap();
        assert_eq!(
            snapshots[&pixmap].metadata,
            WindowMetadata::default(),
            "transport errors remain eligible for per-field retry"
        );
    }
}

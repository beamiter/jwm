//! Position and stacking belong to the parent transaction even when the
//! child's own buffer commits are desynchronized (wl_subsurface v1).

use super::{Cacheable, SubsurfaceCachedState, tree::PrivateSurfaceData};
use crate::utils::{Logical, Point};
use wayland_server::{
    DisplayHandle, Resource, Weak,
    protocol::{wl_subsurface::WlSubsurface, wl_surface::WlSurface},
};

pub(super) enum Location {
    Before,
    After,
}

#[derive(Clone, Debug)]
struct Placement {
    surface: Weak<WlSurface>,
    // None marks the parent. Destroying a role invalidates queued snapshots
    // even if the same wl_surface later becomes a child of the same parent.
    role: Option<Weak<WlSubsurface>>,
    location: Point<i32, Logical>,
}

#[derive(Debug, Default)]
pub(super) struct SubsurfaceLayout {
    order: Vec<Placement>,
    dirty: bool,
    latch: bool,
}

impl SubsurfaceLayout {
    pub fn add(&mut self, parent: &WlSurface, surface: &WlSurface, role: &WlSubsurface) {
        if self.order.is_empty() {
            self.order.push(Placement {
                surface: parent.downgrade(),
                role: None,
                location: (0, 0).into(),
            });
        }
        self.order.push(Placement {
            surface: surface.downgrade(),
            role: Some(role.downgrade()),
            location: (0, 0).into(),
        });
    }

    pub fn remove(&mut self, child: &WlSurface) {
        self.order.retain(|p| p.surface.id() != child.id());
    }

    pub fn position(&mut self, surface: &WlSurface, location: Point<i32, Logical>) {
        if let Some(child) = self.order.iter_mut().find(|p| p.surface.id() == surface.id()) {
            self.dirty |= child.location != location;
            child.location = location;
        }
    }

    pub fn reorder(&mut self, surface: &WlSurface, to: Location, relative_to: &WlSurface) -> Result<(), ()> {
        let index = |s: &WlSurface| self.order.iter().position(|p| p.surface.id() == s.id()).ok_or(());
        let from = index(surface)?;
        let other = index(relative_to)?;
        if from == other {
            return Err(());
        }
        let target = other - usize::from(from < other) + usize::from(matches!(to, Location::After));
        if from != target {
            let entry = self.order.remove(from);
            self.order.insert(target, entry);
            self.dirty = true;
        }
        Ok(())
    }

    // An ancestor may apply the last synchronized parent state without
    // committing any new requests made since that parent's wl_surface.commit.
    pub fn parent_commit(&mut self) {
        self.latch = std::mem::take(&mut self.dirty);
    }

    pub fn apply(&mut self, children: &mut [WlSurface]) -> bool {
        let mut changed = false;
        // New roles are always appended at the top. A snapshot only replaces
        // the prefix that existed at commit time and still exists today.
        let mut slots = children.iter_mut();
        for entry in std::mem::take(&mut self.order) {
            if entry.role.as_ref().is_some_and(|role| !role.is_alive()) {
                continue;
            }
            let Ok(surface) = entry.surface.upgrade() else {
                continue;
            };
            if entry.role.is_some() {
                PrivateSurfaceData::with_states(&surface, |states| {
                    let mut position = states.cached_state.get::<SubsurfaceCachedState>();
                    if position.current().location != entry.location {
                        // Discard child snapshots of the previous offset. A later
                        // independent buffer commit must never roll it back.
                        *position = Default::default();
                        position.current().location = entry.location;
                        position.pending().location = entry.location;
                        changed = true;
                    }
                });
            }
            if let Some(slot) = slots.next() {
                if *slot != surface {
                    *slot = surface;
                    changed = true;
                }
            }
        }
        changed
    }
}

impl Cacheable for SubsurfaceLayout {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        if std::mem::take(&mut self.latch) {
            Self {
                order: self.order.clone(),
                ..Self::default()
            }
        } else {
            Self::default()
        }
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        if !self.order.is_empty() {
            *into = self;
        }
    }
}

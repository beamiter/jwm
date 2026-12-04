//! Whole-image and rectangular anchors in the displayed full-frame pixel space.

use serde::{Deserialize, Serialize};

const FORMAT_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImageFrame {
    width: u32,
    height: u32,
}

impl ImageFrame {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        let frame = Self { width, height };
        frame.is_valid().then_some(frame)
    }

    pub fn dimensions(self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn is_valid(self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// Top-left-origin bounds in pixels, with exclusive right and bottom edges.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImageRegion {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl ImageRegion {
    pub fn new(left: u32, top: u32, right: u32, bottom: u32) -> Option<Self> {
        (left < right && top < bottom).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    pub fn bounds(self) -> (u32, u32, u32, u32) {
        (self.left, self.top, self.right, self.bottom)
    }

    fn fits(self, frame: ImageFrame) -> bool {
        self.left < self.right
            && self.top < self.bottom
            && self.right <= frame.width
            && self.bottom <= frame.height
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageSelection {
    Whole,
    Region(ImageRegion),
}

/// Pixels are relative to the full decoder-oriented frame, before preview
/// reduction or window zoom. The enclosing excerpt binds the source version.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImageAnchor {
    version: u32,
    frame: ImageFrame,
    selection: ImageSelection,
}

impl ImageAnchor {
    pub fn capture(frame: ImageFrame, selection: ImageSelection) -> Option<Self> {
        let anchor = Self {
            version: FORMAT_VERSION,
            frame,
            selection,
        };
        anchor.is_valid().then_some(anchor)
    }

    pub fn frame(self) -> ImageFrame {
        self.frame
    }

    pub fn selection(self) -> ImageSelection {
        self.selection
    }

    pub fn is_valid(self) -> bool {
        self.version == FORMAT_VERSION
            && self.frame.is_valid()
            && match self.selection {
                ImageSelection::Whole => true,
                ImageSelection::Region(region) => region.fits(self.frame),
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_is_nonempty_and_stays_inside_the_oriented_frame() {
        assert!(ImageFrame::new(0, 40).is_none());
        assert!(ImageRegion::new(0, 1, 0, 2).is_none());
        assert!(ImageRegion::new(0, 2, 1, 1).is_none());
        let frame = ImageFrame::new(32, 64).unwrap();
        let region = ImageRegion::new(2, 1, 32, 64).unwrap();
        let selection = ImageSelection::Region(region);
        assert_eq!(
            ImageAnchor::capture(frame, selection).unwrap().selection(),
            selection
        );
        let overflow = ImageRegion::new(1, 1, 33, 64).unwrap();
        assert!(ImageAnchor::capture(frame, ImageSelection::Region(overflow)).is_none());
    }
}

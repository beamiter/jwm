//! Exact bounded transport for one sequential JPEG viewport batch. A caller
//! must require successful child exit and seal the file before reading it.
use crate::jpeg_fd::{JpegRect, region_bytes};
use std::io::{self, Write};

const MAGIC: [u8; 4] = *b"JRB1";
const HEADER: usize = 20;
const RECORD: usize = 20;
const MAX_ARGUMENT_BYTES: usize = 2048;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchPlan {
    size: (u32, u32),
    denominator: u32,
    rects: Vec<JpegRect>,
    payload_bytes: usize,
}

impl BatchPlan {
    pub fn new(size: (u32, u32), denominator: u32, rects: Vec<JpegRect>) -> Option<Self> {
        let payload_bytes = region_bytes(size, denominator, &rects).ok()?;
        Some(Self {
            size,
            denominator,
            rects,
            payload_bytes,
        })
    }
    pub fn size(&self) -> (u32, u32) {
        self.size
    }
    pub fn denominator(&self) -> u32 {
        self.denominator
    }
    pub fn rects(&self) -> &[JpegRect] {
        &self.rects
    }
    pub fn packet_bytes(&self) -> usize {
        HEADER + RECORD * self.rects.len() + self.payload_bytes
    }
    pub fn argument(&self) -> String {
        use std::fmt::Write;
        let mut result = format!("{},{},{}", self.size.0, self.size.1, self.denominator);
        for r in &self.rects {
            // Writing to String cannot fail.
            write!(&mut result, ";{},{},{},{}", r.x, r.y, r.width, r.height).unwrap();
        }
        result
    }
    pub fn parse(argument: &str) -> Option<Self> {
        if argument.len() > MAX_ARGUMENT_BYTES {
            return None;
        }
        let mut parts = argument.split(';');
        let mut dimensions = parts.next()?.split(',');
        let size = (
            dimensions.next()?.parse().ok()?,
            dimensions.next()?.parse().ok()?,
        );
        let denominator = dimensions.next()?.parse().ok()?;
        if dimensions.next().is_some() {
            return None;
        }
        let mut rects = Vec::new();
        for part in parts {
            if rects.len() == 64 {
                return None;
            }
            let mut fields = part.split(',');
            let r = JpegRect {
                x: fields.next()?.parse().ok()?,
                y: fields.next()?.parse().ok()?,
                width: fields.next()?.parse().ok()?,
                height: fields.next()?.parse().ok()?,
            };
            if fields.next().is_some() {
                return None;
            }
            rects.push(r);
        }
        Self::new(size, denominator, rects)
    }
    /// The bytes are *already* in the native Cairo ARGB32 word layout,
    /// opaque because the admitted JPEGs have no alpha. Never write a
    /// success header unless every expected rectangle and length match.
    pub fn write_packet(
        &self,
        out: &mut impl Write,
        regions: &[(JpegRect, Vec<u8>)],
    ) -> io::Result<()> {
        if regions.len() != self.rects.len()
            || regions
                .iter()
                .zip(&self.rects)
                .any(|((actual, pixels), expected)| {
                    actual != expected || pixels.len() != rect_bytes(*expected)
                })
        {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        out.write_all(&MAGIC)?;
        for v in [
            self.size.0,
            self.size.1,
            self.denominator,
            self.rects.len() as u32,
        ] {
            out.write_all(&v.to_le_bytes())?;
        }
        for (r, pixels) in regions {
            for v in [r.x, r.y, r.width, r.height, pixels.len() as u32] {
                out.write_all(&v.to_le_bytes())?;
            }
            out.write_all(pixels)?;
        }
        out.flush()
    }
    /// Check exact order, geometry, lengths and complete packet before any
    /// view can escape. Caller still owns the sealed map and byte reservation.
    pub fn read_packet<'a>(&self, bytes: &'a [u8]) -> Option<Vec<(JpegRect, &'a [u8])>> {
        if bytes.len() != self.packet_bytes() || bytes.get(..4)? != MAGIC {
            return None;
        }
        let get = |at: usize| -> Option<u32> {
            Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        };
        if [get(4)?, get(8)?, get(12)?, get(16)?]
            != [
                self.size.0,
                self.size.1,
                self.denominator,
                self.rects.len() as u32,
            ]
        {
            return None;
        }
        let mut at = HEADER;
        let mut regions = Vec::with_capacity(self.rects.len());
        for &r in &self.rects {
            let n = rect_bytes(r);
            if [
                get(at)?,
                get(at + 4)?,
                get(at + 8)?,
                get(at + 12)?,
                get(at + 16)?,
            ] != [r.x, r.y, r.width, r.height, n as u32]
            {
                return None;
            }
            at = at.checked_add(RECORD)?;
            let end = at.checked_add(n)?;
            regions.push((r, bytes.get(at..end)?));
            at = end;
        }
        (at == bytes.len()).then_some(regions)
    }
}

fn rect_bytes(r: JpegRect) -> usize {
    // Only called for rectangles checked by BatchPlan::new.
    r.width as usize * r.height as usize * 4
}

#[cfg(test)]
mod tests {
    use super::*;
    fn plan() -> BatchPlan {
        BatchPlan::new(
            (16001, 12001),
            4,
            vec![
                JpegRect {
                    x: 0,
                    y: 0,
                    width: 513,
                    height: 513,
                },
                JpegRect {
                    x: 3980,
                    y: 2990,
                    width: 21,
                    height: 11,
                },
                JpegRect {
                    x: 111,
                    y: 13,
                    width: 83,
                    height: 129,
                },
            ],
        )
        .unwrap()
    }
    #[test]
    fn exact_plan_and_argument_bounds() {
        let p = plan();
        assert_eq!(BatchPlan::parse(&p.argument()), Some(p.clone()));
        assert_eq!(p.size(), (16001, 12001));
        assert_eq!(p.denominator(), 4);
        assert_eq!(p.rects().len(), 3);
        for bad in [
            "",
            "16001,12001,4",
            "16001,12001,3;0,0,1,1",
            "16001,12001,4;4001,3000,1,1",
            "16001,12001,4;4294967295,0,2,1",
            "16001,12001,4;0,0,1,1,1",
            "16001,12001,4;0,0,1,1;",
        ] {
            assert!(BatchPlan::parse(bad).is_none(), "{bad}");
        }
        assert!(BatchPlan::parse(&format!("16001,12001,4{}", ";0,0,1,1".repeat(65))).is_none());
        assert!(BatchPlan::parse(&"0".repeat(2049)).is_none());
    }

    #[test]
    fn entire_packet_checked_and_no_partial_result() {
        let p = plan();
        let regions: Vec<_> = p
            .rects()
            .iter()
            .copied()
            .enumerate()
            .map(|(i, r)| (r, vec![i as u8 + 1; rect_bytes(r)]))
            .collect();
        let mut wire = Vec::new();
        p.write_packet(&mut wire, &regions).unwrap();
        assert_eq!(wire.len(), p.packet_bytes());
        assert_eq!(
            p.read_packet(&wire)
                .unwrap()
                .iter()
                .map(|(r, b)| (*r, *b))
                .collect::<Vec<_>>(),
            regions
                .iter()
                .map(|(r, b)| (*r, b.as_slice()))
                .collect::<Vec<_>>()
        );
        for i in [
            0,
            4,
            8,
            12,
            16,
            20,
            24,
            28,
            32,
            36,
            HEADER + RECORD + rect_bytes(regions[0].0),
        ] {
            let mut corrupt = wire.clone();
            corrupt[i] ^= 1;
            assert!(p.read_packet(&corrupt).is_none(), "offset {i}");
        }
        for n in [0, 4, 19, 20, HEADER + RECORD, wire.len() - 1] {
            assert!(p.read_packet(&wire[..n]).is_none(), "length {n}");
        }
        wire.push(0);
        assert!(p.read_packet(&wire).is_none());
        let mut wrong = regions;
        wrong.swap(0, 1);
        let mut empty = Vec::new();
        assert!(p.write_packet(&mut empty, &wrong).is_err());
        assert!(empty.is_empty());
    }
}

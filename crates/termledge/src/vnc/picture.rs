use std::time::{Duration, Instant};

/// Only the RFB wire pixel format changes. This client never requests a resize.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    Low = 1,
    Medium = 2,
    High = 3,
}

impl Depth {
    pub fn from_menu(value: i32) -> Option<Self> {
        match value {
            1 => Some(Self::Low),
            2 => Some(Self::Medium),
            3 => Some(Self::High),
            _ => None,
        }
    }

    pub fn format(self) -> [u8; 20] {
        // SetPixelFormat, little-endian true colour, RGB332 / RGB565 / RGBX.
        let (bits, depth, r, g, b, rs, gs, bs) = match self {
            Self::Low => (8, 8, 7, 7, 3, 5, 2, 0),
            Self::Medium => (16, 16, 31, 63, 31, 11, 5, 0),
            Self::High => (32, 24, 255, 255, 255, 0, 8, 16),
        };
        [
            0, 0, 0, 0, bits, depth, 0, 1, 0, r, 0, g, 0, b, rs, gs, bs, 0, 0, 0,
        ]
    }

    pub fn bytes(self) -> usize {
        match self {
            Self::Low => 1,
            Self::Medium => 2,
            Self::High => 4,
        }
    }

    // Read compact rows directly into the RGBA buffer, then expand backwards
    // so the destination never overwrites a pixel that has yet to be read.
    pub fn expand(self, row: &mut [u8]) {
        if self == Self::High {
            for a in row.iter_mut().skip(3).step_by(4) {
                *a = 255;
            }
            return;
        }
        for i in (0..row.len() / 4).rev() {
            let rgb = match self {
                Self::Low => {
                    let p = u16::from(row[i]);
                    [(p >> 5) * 255 / 7, ((p >> 2) & 7) * 255 / 7, (p & 3) * 85]
                }
                Self::Medium => {
                    let p = u16::from_le_bytes([row[2 * i], row[2 * i + 1]]);
                    [
                        (p >> 11) * 255 / 31,
                        ((p >> 5) & 63) * 255 / 63,
                        (p & 31) * 255 / 31,
                    ]
                }
                Self::High => unreachable!(),
            };
            row[4 * i..4 * i + 4].copy_from_slice(&[rgb[0] as u8, rgb[1] as u8, rgb[2] as u8, 255]);
        }
    }
}

#[derive(Default)]
pub struct Auto {
    rate: Option<f64>,
    changed: Option<Instant>,
}

impl Auto {
    // Only time actual framebuffer traffic, excluding idle waits for changes.
    // Hysteresis and a cooldown prevent repeated expensive full-screen refreshes.
    pub fn choose(
        &mut self,
        current: Depth,
        bytes: usize,
        elapsed: Duration,
        now: Instant,
    ) -> Depth {
        if bytes < 64 * 1024 {
            return current;
        }
        let mbps = bytes as f64 * 8.0 / elapsed.as_secs_f64().max(0.001) / 1_000_000.;
        let rate = self.rate.map_or(mbps, |r| r * 0.65 + mbps * 0.35);
        self.rate = Some(rate);
        if self
            .changed
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(5))
        {
            return current;
        }
        let next = match current {
            Depth::Low if rate < 12. => Depth::Low,
            _ if rate < 8. => Depth::Low,
            Depth::High if rate >= 32. => Depth::High,
            _ if rate >= 48. => Depth::High,
            _ => Depth::Medium,
        };
        if current != next {
            self.changed = Some(now);
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adaptive_depth_ignores_idle_and_small_updates_and_does_not_flap() {
        let mut auto = Auto::default();
        let now = Instant::now();
        assert_eq!(
            auto.choose(Depth::High, 2048, Duration::from_secs(10), now),
            Depth::High
        );
        assert_eq!(
            auto.choose(Depth::High, 1_000_000, Duration::from_secs(2), now),
            Depth::Low
        );
        assert_eq!(
            auto.choose(Depth::Low, 1_000_000, Duration::from_millis(20), now),
            Depth::Low
        );
        assert_eq!(
            auto.choose(
                Depth::Low,
                1_000_000,
                Duration::from_millis(20),
                now + Duration::from_secs(6)
            ),
            Depth::High
        );
        assert_eq!(
            Auto::default().choose(Depth::High, 1_000_000, Duration::from_millis(500), now),
            Depth::Medium
        );
    }

    #[test]
    fn packed_rgb_expands_in_place() {
        for (depth, wire) in [
            (Depth::Low, vec![224, 28, 3]),
            (Depth::Medium, vec![0, 248, 224, 7, 31, 0]),
            (Depth::High, vec![255, 0, 0, 0, 0, 255, 0, 0, 0, 0, 255, 0]),
        ] {
            let mut row = [0; 12];
            row[..wire.len()].copy_from_slice(&wire);
            depth.expand(&mut row);
            assert_eq!(row, [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255]);
            assert_eq!(depth.format()[4] as usize, depth.bytes() * 8);
        }
    }
}

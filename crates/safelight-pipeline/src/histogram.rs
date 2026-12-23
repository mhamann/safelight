//! Histograms of rendered (8-bit, display-encoded) images: what the Develop view shows
//! above the sliders. The GPU computes the same thing in `safelight-gpu`.

/// Per-channel counts of 8-bit output values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Histogram {
    pub red: [u32; 256],
    pub green: [u32; 256],
    pub blue: [u32; 256],
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            red: [0; 256],
            green: [0; 256],
            blue: [0; 256],
        }
    }
}

impl Histogram {
    /// From packed pixels (`channels` bytes each, RGB first), sampling every `stride`-th
    /// pixel in both directions (stride 2 = a quarter of the pixels, as on the GPU).
    pub fn from_pixels(
        pixels: &[u8],
        width: usize,
        height: usize,
        channels: usize,
        stride: usize,
    ) -> Self {
        Self::from_pixels_where(pixels, width, height, channels, stride, |_, _| true)
    }

    /// [`Histogram::from_pixels`] counting only pixels `keep(x, y)` says to (e.g. those
    /// a crop keeps: [`crate::Crop::keeps`]).
    pub fn from_pixels_where(
        pixels: &[u8],
        width: usize,
        height: usize,
        channels: usize,
        stride: usize,
        keep: impl Fn(usize, usize) -> bool,
    ) -> Self {
        let mut h = Self::default();
        let stride = stride.max(1);
        for y in (0..height).step_by(stride) {
            for x in (0..width).step_by(stride) {
                if !keep(x, y) {
                    continue;
                }
                let i = (y * width + x) * channels;
                if let Some(p) = pixels.get(i..i + 3) {
                    h.red[p[0] as usize] += 1;
                    h.green[p[1] as usize] += 1;
                    h.blue[p[2] as usize] += 1;
                }
            }
        }
        h
    }

    /// From the GPU's 768 bins (red, green, blue).
    pub fn from_bins(bins: &[u32]) -> Self {
        let mut h = Self::default();
        if bins.len() >= 768 {
            h.red.copy_from_slice(&bins[..256]);
            h.green.copy_from_slice(&bins[256..512]);
            h.blue.copy_from_slice(&bins[512..768]);
        }
        h
    }

    pub fn total(&self) -> u64 {
        self.green.iter().map(|v| *v as u64).sum()
    }

    /// Fraction of samples with any channel at 0 / at 255 (an upper bound per channel,
    /// since channels are counted separately): the clipping warnings.
    pub fn clipped(&self) -> (f32, f32) {
        let total = self.total().max(1) as f32;
        let low = self.red[0].max(self.green[0]).max(self.blue[0]) as f32 / total;
        let high = self.red[255].max(self.green[255]).max(self.blue[255]) as f32 / total;
        (low, high)
    }

    /// Sum of absolute count differences relative to the total: 0 = identical.
    pub fn distance(&self, other: &Self) -> f64 {
        let diff: u64 = [
            (&self.red, &other.red),
            (&self.green, &other.green),
            (&self.blue, &other.blue),
        ]
        .iter()
        .flat_map(|(a, b)| a.iter().zip(b.iter()))
        .map(|(a, b)| a.abs_diff(*b) as u64)
        .sum();
        diff as f64 / (3 * self.total().max(1)) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_sampled_pixels_per_channel() {
        // 4×2 RGBA, stride 2 → pixels (0,0) and (2,0).
        let mut px = vec![0u8; 4 * 2 * 4];
        px[0..3].copy_from_slice(&[10, 20, 255]);
        px[8..11].copy_from_slice(&[10, 0, 30]);
        let h = Histogram::from_pixels(&px, 4, 2, 4, 2);
        assert_eq!(h.total(), 2);
        assert_eq!(h.red[10], 2);
        assert_eq!((h.green[20], h.green[0]), (1, 1));
        assert_eq!((h.blue[255], h.blue[30]), (1, 1));
        assert_eq!(h.clipped(), (0.5, 0.5));
        assert_eq!(h.distance(&h), 0.0);
    }
}

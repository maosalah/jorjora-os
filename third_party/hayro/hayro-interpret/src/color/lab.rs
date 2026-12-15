use super::ToRgb;
use hayro_syntax::object::Dict;
use hayro_syntax::object::dict::keys::{BLACK_POINT, RANGE, WHITE_POINT};

#[derive(Debug, Clone)]
pub(crate) struct Lab {
    pub(super) range: [f32; 4],
    wp: [f32; 3],
}

impl Lab {
    pub(super) fn new(dict: &Dict<'_>) -> Option<Self> {
        let wp = dict.get::<[f32; 3]>(WHITE_POINT).unwrap_or([0.9505, 1.0, 1.089]);
        let _black_point = dict.get::<[f32; 3]>(BLACK_POINT).unwrap_or([0.0, 0.0, 0.0]);
        let range = dict.get::<[f32; 4]>(RANGE).unwrap_or([-100.0, 100.0, -100.0, 100.0]);
        Some(Self { range, wp })
    }
}

fn finv(t: f32) -> f32 { if t > 6.0 / 29.0 { t * t * t } else { 3.0 * (6.0f32 / 29.0).powi(2) * (t - 4.0 / 29.0) } }
fn gamma(c: f32) -> u8 {
    let c = c.clamp(0.0, 1.0);
    let v = if c <= 0.0031308 { 12.92 * c } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
    (v * 255.0 + 0.5) as u8
}

// no_std port: analytic Lab (u8-encoded L*0..100, a/b -128..127) -> sRGB.
impl ToRgb for Lab {
    fn convert(&self, input: &[u8], output: &mut [u8]) -> Option<()> {
        for (i, o) in input.chunks_exact(3).zip(output.chunks_exact_mut(3)) {
            let l = i[0] as f32 * 100.0 / 255.0;
            let a = i[1] as f32 - 128.0;
            let b = i[2] as f32 - 128.0;
            let fy = (l + 16.0) / 116.0;
            let x = self.wp[0] * finv(fy + a / 500.0);
            let y = self.wp[1] * finv(fy);
            let z = self.wp[2] * finv(fy - b / 200.0);
            o[0] = gamma(3.2406 * x - 1.5372 * y - 0.4986 * z);
            o[1] = gamma(-0.9689 * x + 1.8758 * y + 0.0415 * z);
            o[2] = gamma(0.0557 * x - 0.2040 * y + 1.0570 * z);
        }
        Some(())
    }

    fn convert_in_place(&self, input: &mut [u8]) -> Option<()> {
        let src: std::vec::Vec<u8> = input.to_vec();
        self.convert(&src, input)
    }
}

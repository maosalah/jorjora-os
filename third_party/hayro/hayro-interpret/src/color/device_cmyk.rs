use super::ToRgb;

#[derive(Debug, Clone)]
pub(crate) struct DeviceCmyk;

// no_std port: naive CMYK -> RGB instead of the CGATS ICC transform.
impl ToRgb for DeviceCmyk {
    fn convert(&self, input: &[u8], output: &mut [u8]) -> Option<()> {
        for (i, o) in input.chunks_exact(4).zip(output.chunks_exact_mut(3)) {
            let k = 255 - i[3] as u32;
            o[0] = ((255 - i[0] as u32) * k / 255) as u8;
            o[1] = ((255 - i[1] as u32) * k / 255) as u8;
            o[2] = ((255 - i[2] as u32) * k / 255) as u8;
        }
        Some(())
    }
}

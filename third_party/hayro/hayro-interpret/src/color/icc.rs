// no_std port: moxcms (std-only) removed. ICC profiles are never constructed, so
// ICCBased colour spaces fall back to /Alternate or the /N device space.
use super::{ToLuma, ToRgb};
use std::fmt::{Debug, Formatter};

#[derive(Clone)]
pub(crate) struct ICCProfile { n: usize }

impl Debug for ICCProfile {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result { write!(f, "ICCColor {{..}}") }
}

impl ICCProfile {
    pub(super) fn new(_profile: &[u8], _number_components: usize) -> Option<Self> { None }
    pub(super) fn number_components(&self) -> usize { self.n }
    pub(super) fn is_srgb(&self) -> bool { false }
    pub(super) fn is_lab(&self) -> bool { false }
}

impl ToRgb for ICCProfile {
    fn convert(&self, _input: &[u8], _output: &mut [u8]) -> Option<()> { None }
    fn convert_in_place(&self, _input: &mut [u8]) -> Option<()> { None }
}

impl ToLuma for ICCProfile {
    fn to_luma(&self, _input: &mut [u8]) -> Option<()> { None }
}

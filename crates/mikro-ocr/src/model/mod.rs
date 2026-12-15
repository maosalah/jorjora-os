//! The networks: burn-onnx generated code (checked in, see tools/regen.sh)
//! plus hand-written *staged* forwards so inference can be sliced across
//! several `OcrJob::step` calls (one generated sub-module per slice).
//!
//! The staged forwards mirror each generated `Model::forward` exactly; if a
//! regen changes the sub-module split, update the matching `step` below (the
//! host tests compare staged and one-shot forwards).

#![allow(clippy::all, unused_imports, dead_code)]

use alloc::vec::Vec;
use burn::module::Module;
use burn::tensor::{Bytes, Tensor};
use burn_store::{BurnpackStore, ModuleSnapshot};

use crate::Error;

pub(crate) type Device = burn::prelude::Device;

/// Load `.bpk` bytes into a freshly constructed module, rejecting files whose
/// tensor set does not match the architecture (instead of panicking like the
/// generated `from_bytes`).
fn load<M: ModuleSnapshot>(mut m: M, bytes: Vec<u8>) -> Result<M, Error> {
    let mut store = BurnpackStore::from_bytes(Some(Bytes::from_bytes_vec(bytes)));
    match m.load_from(&mut store) {
        Ok(r) if r.missing.is_empty() && r.errors.is_empty() && !r.applied.is_empty() => Ok(m),
        _ => Err(Error::BadWeights),
    }
}

pub mod en_det {
    include!("en_det.rs");

    /// Staged forward state. `Input` → … → `Out(prob map [1,1,H,W])`.
    pub enum Run {
        Input(Tensor<4>),
        S1(Tensor<4>, Tensor<4>, Tensor<4>),
        S2(Tensor<4>, Tensor<4>, Tensor<4>, Tensor<4>),
        Out(Tensor<4>),
    }
    pub const STAGES: u32 = 3;

    impl Model {
        pub fn step(&self, r: Run) -> Run {
            match r {
                Run::Input(x) => {
                    let (a5, a4, a2) = self.submodule1.forward(x);
                    Run::S1(a5, a4, a2)
                }
                Run::S1(a5, a4, a2) => {
                    let (h20, a8) = self.submodule2.forward(a5);
                    Run::S2(h20, a8, a4, a2)
                }
                Run::S2(h20, a8, a4, a2) => Run::Out(self.submodule3.forward(h20, a8, a4, a2)),
                o => o,
            }
        }
    }
}

pub mod en_rec {
    include!("en_rec.rs");

    pub enum Run {
        Input(Tensor<4>),
        S1(Tensor<4>),
        S2(Tensor<4>),
        S3(Tensor<4>),
        S4(Tensor<3>, Tensor<4>),
        Out(Tensor<3>),
    }
    pub const STAGES: u32 = 5;

    impl Model {
        pub fn step(&self, r: Run) -> Run {
            match r {
                Run::Input(x) => Run::S1(self.submodule1.forward(x)),
                Run::S1(x) => Run::S2(self.submodule2.forward(x)),
                Run::S2(x) => Run::S3(self.submodule3.forward(x)),
                Run::S3(x) => {
                    let (a, p) = self.submodule4.forward(x);
                    Run::S4(a, p)
                }
                Run::S4(a, p) => Run::Out(self.submodule5.forward(a, p)),
                o => o,
            }
        }
    }
}

pub mod ar_rec {
    include!("ar_rec.rs");

    pub enum Run {
        Input(Tensor<4>),
        S1(Tensor<4>),
        S2(Tensor<3>, i64, Tensor<4>),
        Out(Tensor<3>),
    }
    pub const STAGES: u32 = 3;

    impl Model {
        pub fn step(&self, r: Run) -> Run {
            match r {
                Run::Input(x) => Run::S1(self.submodule1.forward(x)),
                Run::S1(x) => {
                    let (a, s, b) = self.submodule2.forward(x);
                    Run::S2(a, s, b)
                }
                Run::S2(a, s, b) => Run::Out(self.submodule3.forward(a, s, b)),
                o => o,
            }
        }
    }
}

/// Detection network (DB, PP-OCRv3).
pub(crate) struct DetNet(en_det::Model);

impl DetNet {
    pub fn load(bytes: Vec<u8>, dev: &Device) -> Result<Self, Error> {
        Ok(DetNet(load(en_det::Model::new(dev), bytes)?))
    }
    pub fn begin(&self, x: Tensor<4>) -> DetRun {
        DetRun(en_det::Run::Input(x))
    }
    /// Run one stage; returns the probability map `[1,1,H,W]` once finished.
    pub fn step(&self, r: DetRun) -> Result<Tensor<4>, DetRun> {
        match self.0.step(r.0) {
            en_det::Run::Out(t) => Ok(t),
            s => Err(DetRun(s)),
        }
    }
    pub fn stages(&self) -> u32 {
        en_det::STAGES
    }
    pub fn forward(&self, x: Tensor<4>) -> Tensor<4> {
        self.0.forward(x)
    }
}

pub(crate) struct DetRun(en_det::Run);

/// Which recognition architecture a weights file is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecArch {
    /// PP-OCRv3 English (97 classes: blank + 95 + space).
    En,
    /// PP-OCRv3 Arabic script (163 classes: blank + 161 + space).
    Ar,
}

impl RecArch {
    pub fn classes(self) -> usize {
        match self {
            RecArch::En => 97,
            RecArch::Ar => 163,
        }
    }
    pub fn from_classes(n: usize) -> Option<RecArch> {
        match n {
            97 => Some(RecArch::En),
            163 => Some(RecArch::Ar),
            _ => None,
        }
    }
}

pub(crate) enum RecNet {
    En(en_rec::Model),
    Ar(ar_rec::Model),
}

pub(crate) enum RecRun {
    En(en_rec::Run),
    Ar(ar_rec::Run),
}

impl RecNet {
    pub fn load(arch: RecArch, bytes: Vec<u8>, dev: &Device) -> Result<Self, Error> {
        Ok(match arch {
            RecArch::En => RecNet::En(load(en_rec::Model::new(dev), bytes)?),
            RecArch::Ar => RecNet::Ar(load(ar_rec::Model::new(dev), bytes)?),
        })
    }
    pub fn stages(&self) -> u32 {
        match self {
            RecNet::En(_) => en_rec::STAGES,
            RecNet::Ar(_) => ar_rec::STAGES,
        }
    }
    pub fn begin(&self, x: Tensor<4>) -> RecRun {
        match self {
            RecNet::En(_) => RecRun::En(en_rec::Run::Input(x)),
            RecNet::Ar(_) => RecRun::Ar(ar_rec::Run::Input(x)),
        }
    }
    /// Run one stage; returns the per-timestep class probabilities
    /// `[1, T, classes]` once finished.
    pub fn step(&self, r: RecRun) -> Result<Tensor<3>, RecRun> {
        match (self, r) {
            (RecNet::En(m), RecRun::En(s)) => match m.step(s) {
                en_rec::Run::Out(t) => Ok(t),
                s => Err(RecRun::En(s)),
            },
            (RecNet::Ar(m), RecRun::Ar(s)) => match m.step(s) {
                ar_rec::Run::Out(t) => Ok(t),
                s => Err(RecRun::Ar(s)),
            },
            (_, r) => Err(r),
        }
    }
    pub fn forward(&self, x: Tensor<4>) -> Tensor<3> {
        match self {
            RecNet::En(m) => m.forward(x),
            RecNet::Ar(m) => m.forward(x),
        }
    }
}

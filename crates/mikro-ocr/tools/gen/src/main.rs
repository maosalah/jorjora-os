//! Usage: mikro-ocr-gen <out_dir> <model.onnx>...
//! Writes `<out_dir>/<name>.rs` (model code, LoadStrategy::Bytes) and
//! `<out_dir>/<name>.bpk` (burnpack weights) for every input.
use burn_onnx::{LoadStrategy, ModelGen};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    assert!(args.len() >= 2, "usage: mikro-ocr-gen <out_dir> <model.onnx>...");
    let mut g = ModelGen::new();
    g.out_dir(&args[0]).load_strategy(LoadStrategy::Bytes);
    for a in &args[1..] {
        g.input(a);
    }
    g.run_from_cli();
}

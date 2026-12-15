//! Embeds the kernel-signing public key (`crates/kernel/keys/kernel_ed25519.pub`,
//! raw 32 bytes) into the loader. When the key pair does not exist yet it is
//! generated with openssl (the private half, `kernel_ed25519.pem`, is
//! gitignored; `scripts/mkesp.sh` signs kernels with it).
use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let keys = manifest.join("../kernel/keys");
    let pem = keys.join("kernel_ed25519.pem");
    let public = keys.join("kernel_ed25519.pub");
    println!("cargo:rerun-if-changed={}", public.display());
    println!("cargo:rerun-if-changed={}", pem.display());
    if !public.exists() {
        fs::create_dir_all(&keys).expect("create crates/kernel/keys");
        if !pem.exists() {
            let ok = Command::new("openssl")
                .args(["genpkey", "-algorithm", "ed25519", "-out"])
                .arg(&pem)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            assert!(ok, "openssl genpkey failed (is openssl installed?)");
        }
        // openssl pkey -in <pem> -pubout -outform DER | tail -c 32 > <pub>
        let out = Command::new("openssl")
            .args(["pkey", "-pubout", "-outform", "DER", "-in"])
            .arg(&pem)
            .output()
            .expect("run openssl pkey");
        assert!(out.status.success() && out.stdout.len() >= 32, "openssl pkey -pubout failed");
        fs::write(&public, &out.stdout[out.stdout.len() - 32..]).expect("write kernel_ed25519.pub");
        println!("cargo:warning=generated kernel signing key pair in {}", keys.display());
    }
    let key = fs::read(&public).expect("read kernel_ed25519.pub");
    assert_eq!(key.len(), 32, "{} must be the raw 32-byte Ed25519 public key", public.display());
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("kernel_ed25519.pub");
    fs::write(out, key).unwrap();
}

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    // aarch64 port: the kernel image is linked for QEMU `virt` (src/arm64/link.ld,
    // docs/arm64-port.md), and the Ring-3 userland + GUI are built for
    // `aarch64-unknown-none` and staged OUTSIDE the source tree (the tracked
    // x86 binaries in userspace/bin stay untouched) — see `Arch`.
    let arch = if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
        let ld = manifest_dir.join("src/arm64/link.ld");
        println!("cargo:rerun-if-changed={}", ld.display());
        println!("cargo:rustc-link-arg-bins=-T{}", ld.display());
        Arch::Aarch64
    } else {
        Arch::X86_64
    };
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    // The kernel crate lives at `crates/kernel`; the Ring-3 apps, asm bootstrap,
    // and rootfs manifest live at the workspace root (`crates/kernel/../..`).
    let root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root (crates/kernel/../..)")
        .to_path_buf();
    let userspace_dir = root.join("userspace").join("bin");

    println!("cargo:rerun-if-changed={}", root.join("userspace/libc/mikro.inc").display());
    if arch == Arch::Aarch64 {
        println!("cargo:rerun-if-changed={}", root.join("userspace/libc/mikro-aarch64.inc").display());
    }
    println!("cargo:rerun-if-changed={}", userspace_dir.display());
    for entry in fs::read_dir(&userspace_dir).expect("read userspace/bin") {
        let entry = entry.expect("read userspace/bin entry");
        if entry.file_type().map(|kind| kind.is_file()).unwrap_or(false) {
            println!("cargo:rerun-if-changed={}", entry.path().display());
        }
    }

    let mut path = env::var_os("PATH").unwrap_or_default();
    let mut paths = env::split_paths(&path).collect::<Vec<_>>();
    for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
        let extra = PathBuf::from(extra);
        if !paths.iter().any(|p| p == &extra) {
            paths.push(extra);
        }
    }
    path = env::join_paths(paths).expect("valid PATH");

    // Where the built programs are staged for the embed scanner + signer. x86:
    // userspace/bin itself (as always). aarch64: a directory in OUT_DIR, since
    // userspace/bin holds the (tracked) x86 binaries under the same names.
    let stage_dir = match arch {
        Arch::X86_64 => userspace_dir.clone(),
        Arch::Aarch64 => out_dir.join("aarch64-userspace-bin"),
    };
    if arch == Arch::Aarch64 {
        fs::create_dir_all(&stage_dir)
            .unwrap_or_else(|e| panic!("create {}: {e}", stage_dir.display()));
    }

    let mut make = Command::new("make");
    make.arg("-C").arg(&userspace_dir).env("PATH", path.clone());
    if arch == Arch::Aarch64 {
        // The aarch64 twins (`<prog>.aarch64.s`), assembled into OUT.
        make.arg("ARCH=aarch64").arg(format!("OUT={}", stage_dir.display()));
    }
    let status = make.status().expect("failed to invoke make for MikroOS userland");

    if !status.success() {
        panic!("MikroOS userland build failed");
    }

    build_rust_userland(arch, &root, &out_dir, &stage_dir, &path);
    build_rust_gui(arch, &root, &out_dir, &stage_dir, &path);

    // Executable-signing key — a kernel-crate input, so it stays relative to the
    // kernel's own manifest dir (it moved into crates/kernel/keys with the crate).
    //
    // SECURITY: this is the SECRET symmetric HMAC key the signed-exec gate trusts.
    // It must NEVER be committed — anyone with the key can forge a valid signature
    // for a tampered/malicious binary on a trusted path, defeating the gate. The
    // file is gitignored; when absent (fresh clone / CI) we generate a fresh random
    // key here so the build stays self-sufficient. The signer (below) and the
    // verifier (`exec_sig::SIGNING_KEY` via include_bytes!) read this same file, so
    // a per-machine key is internally consistent. For reproducible/shared builds,
    // pre-place a 32-byte key at this path out of band.
    let key_path = manifest_dir.join("keys").join("exec_signing.key");
    if !key_path.exists() {
        if let Some(dir) = key_path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        use std::io::Read;
        let mut k = [0u8; 32];
        fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut k))
            .unwrap_or_else(|e| panic!("generate exec signing key: {e}"));
        fs::write(&key_path, &k)
            .unwrap_or_else(|e| panic!("write signing key {}: {e}", key_path.display()));
        let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
        println!(
            "cargo:warning=generated a fresh exec signing key at {} (gitignored — rotate/secure before production)",
            key_path.display()
        );
    }
    println!("cargo:rerun-if-changed={}", key_path.display());
    let signing_key = fs::read(&key_path)
        .unwrap_or_else(|e| panic!("read signing key {}: {e}", key_path.display()));
    assert_eq!(signing_key.len(), 32, "exec_signing.key must be exactly 32 bytes");

    generate_embedded_user_programs(&root, &stage_dir, &out_dir, &signing_key);
    generate_embedded_assets(&root, &out_dir);
}

/// Target architecture of this kernel build (`CARGO_CFG_TARGET_ARCH`); picks the
/// userland/GUI target triple and where the built programs are staged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arch {
    X86_64,
    Aarch64,
}

/// Remove the parent build's cargo state from a nested `cargo` command so it is
/// not polluted by the kernel's RUSTFLAGS / manifest / lock environment.
fn strip_parent_cargo_env(cmd: &mut Command) {
    for (key, _) in env::vars_os() {
        if let Some(k) = key.to_str() {
            if (k.starts_with("CARGO") && k != "CARGO_HOME")
                || k == "RUSTFLAGS"
                || k == "RUSTC_WRAPPER"
                || k == "RUSTC_WORKSPACE_WRAPPER"
                || k == "RUSTDOCFLAGS"
            {
                cmd.env_remove(key);
            }
        }
    }
}

/// Embed a curated set of GUI assets (fonts, wallpaper, icon + cursor SVGs) and
/// emit a table the kernel installs into the VFS at `/etc/system/assets/...`. The
/// GUI processes load them from there at runtime instead of each binary baking in
/// its own copy — so the font (≈629 KB) is stored once instead of in four
/// binaries, shrinking every GUI program and the overall image.
fn generate_embedded_assets(root: &Path, out_dir: &Path) {
    let gui_assets = root.join("apps").join("gui").join("assets");
    // (clean VFS name under /etc/system/assets, source file under gui/assets)
    let assets: &[(&str, &str)] = &[
        ("fonts/NotoSans-Regular.ttf", "fonts/NotoSans-Regular.ttf"),
        ("fonts/NotoSans-Bold.ttf", "fonts/NotoSans-Bold.ttf"),
        ("fonts/NotoSans_Condensed-Regular.ttf", "fonts/NotoSans_Condensed-Regular.ttf"),
        ("fonts/NotoSansArabic-Regular.ttf", "fonts/NotoSansArabic-Regular.ttf"),
        // Terminal monospace face (SIL OFL 1.1; the licence ships beside it).
        ("fonts/JetBrainsMono-Regular.ttf", "fonts/JetBrainsMono-Regular.ttf"),
        ("fonts/JetBrainsMono-Bold.ttf", "fonts/JetBrainsMono-Bold.ttf"),
        ("fonts/JetBrainsMono-OFL.txt", "fonts/JetBrainsMono-OFL.txt"),
        ("wallpaper.bmp", "wallpaper_bg.bmp"),
        ("login.jpg", "login.jpg"),
        ("icons/folder.svg", "icons/folder-223.svg"),
        ("icons/terminal.svg", "icons/terminal-106.svg"),
        ("icons/settings.svg", "icons/settings-104.svg"),
        ("icons/wifi.svg", "icons/wifi-139.svg"),
        ("icons/volume.svg", "icons/volume-19.svg"),
        ("icons/notification.svg", "icons/notification-20.svg"),
        ("icons/battery.svg", "icons/battery.svg"),
        // Greeter (login screen) line-art icons.
        ("icons/lock.svg", "icons/lock.svg"),
        ("icons/arrow.svg", "icons/arrow.svg"),
        ("icons/power.svg", "icons/power.svg"),
        ("icons/restart.svg", "icons/restart.svg"),
        ("icons/sleep.svg", "icons/sleep.svg"),
        ("icons/globe.svg", "icons/globe.svg"),
        ("icons/check.svg", "icons/check.svg"),
        // File-manager sidebar / toolbar / action line-art icons.
        ("icons/home.svg", "icons/home.svg"),
        ("icons/document.svg", "icons/document.svg"),
        ("icons/download.svg", "icons/download.svg"),
        ("icons/music.svg", "icons/music.svg"),
        ("icons/picture.svg", "icons/picture.svg"),
        ("icons/video.svg", "icons/video.svg"),
        ("icons/trash.svg", "icons/trash.svg"),
        ("icons/drive.svg", "icons/drive.svg"),
        ("icons/star.svg", "icons/star.svg"),
        ("icons/search.svg", "icons/search.svg"),
        ("icons/view-list.svg", "icons/view-list.svg"),
        ("icons/view-grid.svg", "icons/view-grid.svg"),
        ("icons/view-columns.svg", "icons/view-columns.svg"),
        ("icons/chevron.svg", "icons/chevron.svg"),
        ("icons/dots.svg", "icons/dots.svg"),
        ("icons/edit.svg", "icons/edit.svg"),
        ("icons/copy.svg", "icons/copy.svg"),
        ("icons/external.svg", "icons/external.svg"),
        ("icons/plus.svg", "icons/plus.svg"),
        ("icons/folder-flat.svg", "icons/folder-flat.svg"),
        // UI feedback sounds (installed to /etc/system/assets/sounds) — see
        // drivers::ac97 / sys::play_sound_asset. Synthesized (not recorded):
        // 48 kHz/16-bit/stereo PCM WAV, the one format the AC97 driver plays.
        ("sounds/click.wav", "sounds/click.wav"),
        ("sounds/notify.wav", "sounds/notify.wav"),
        // Sample images for the Preview app (installed to /etc/system/assets/pictures).
        ("pictures/scenery.jpg", "pictures/scenery.jpg"),
        ("pictures/mountains.jpg", "pictures/mountains.jpg"),
        ("pictures/dawn.jpg", "pictures/dawn.jpg"),
        // Sample PDF for Preview (an original user guide generated by
        // scripts/gen-sample-pdf.py — no third-party content).
        ("docs/MikroOS-Guide.pdf", "docs/MikroOS-Guide.pdf"),
        ("cursors/arrow.svg", "cursors/arrow.svg"),
        ("cursors/pointer.svg", "cursors/pointer.svg"),
        ("cursors/text.svg", "cursors/text.svg"),
        ("cursors/resize-ns.svg", "cursors/resize-ns.svg"),
        ("cursors/resize-ew.svg", "cursors/resize-ew.svg"),
        ("cursors/resize-nwse.svg", "cursors/resize-nwse.svg"),
        ("cursors/resize-nesw.svg", "cursors/resize-nesw.svg"),
    ];
    let mut out = String::from("pub static EMBEDDED_ASSETS: &[(&str, &[u8])] = &[\n");
    for (vfs_rel, host_rel) in assets {
        let host = gui_assets.join(host_rel);
        if !host.exists() {
            // The wallpaper is optional: without it the compositor draws its
            // built-in gradient (wm::shell_ext), so a checkout that ships no
            // wallpaper image still builds.
            if *vfs_rel == "wallpaper.bmp" {
                // Still watched, so adding one later re-runs this script.
                println!("cargo:rerun-if-changed={}", host.display());
                println!("cargo:warning=no wallpaper at {}; the desktop uses its gradient", host.display());
                continue;
            }
            panic!("embedded asset missing: {}", host.display());
        }
        println!("cargo:rerun-if-changed={}", host.display());
        out.push_str(&format!(
            "    (\"/etc/system/assets/{}\", include_bytes!({:?})),\n",
            vfs_rel,
            host.display().to_string()
        ));
    }
    out.push_str("];\n");
    fs::write(out_dir.join("embedded_assets.rs"), out).expect("write embedded assets table");
}

/// Emit `cargo:rerun-if-changed` for every file under `dir`, recursively.
/// A bare `rerun-if-changed=<dir>` only fires when files are added/removed — NOT
/// when an existing source file is edited — so without this, editing a gui/
/// userland source would leave the staged binary stale and the change wouldn't
/// reach the booted image.
fn watch_dir_recursive(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            watch_dir_recursive(&p);
        } else {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }
}

/// Build the standalone Ring-3 GUI crate under `gui/` and stage its binaries
/// into `userspace/bin/` so the embed scanner picks them up (installed to
/// `/system/*` and `/apps/*` by the install-path mapping).
fn build_rust_gui(
    arch: Arch,
    root: &Path,
    out_dir: &Path,
    userspace_dir: &Path,
    path: &std::ffi::OsString,
) {
    let gui_dir = root.join("apps").join("gui");
    if !gui_dir.join("Cargo.toml").exists() {
        return;
    }

    watch_dir_recursive(&gui_dir.join("src"));
    // ALSO watch each standalone app crate's sources. Without this, editing e.g.
    // terminal/src/main.rs or compositor/src/main.rs does NOT trigger a rebuild
    // (build.rs only re-runs when one of its watched files changes), so the staged
    // binary silently goes stale — shipping old code while the source shows new.
    for app in [
        "compositor", "windowd", "inputd", "desktop", "filemanager", "terminal",
        "settings", "greeter", "calculator", "taskmanager", "preview", "notepad", "paint",
        "camera", "notes", "calendar", "reminders", "photos", "diskutil", "systeminfo",
        "screenshot",
    ] {
        let app_src = gui_dir.join(app).join("src");
        if app_src.exists() {
            watch_dir_recursive(&app_src);
        }
        let app_toml = gui_dir.join(app).join("Cargo.toml");
        if app_toml.exists() {
            println!("cargo:rerun-if-changed={}", app_toml.display());
        }
    }
    println!("cargo:rerun-if-changed={}", gui_dir.join("Cargo.toml").display());
    println!("cargo:rerun-if-changed={}", gui_dir.join("link.ld").display());
    println!("cargo:rerun-if-changed={}", gui_dir.join(".cargo/config.toml").display());
    // Preview's hard-float target spec + the vendored no_std hayro PDF crates.
    watch_dir_recursive(&gui_dir.join("targets"));
    let hayro_dir = root.join("third_party").join("hayro");
    for krate in ["hayro", "hayro-interpret", "std-shim"] {
        watch_dir_recursive(&hayro_dir.join(krate).join("src"));
        println!("cargo:rerun-if-changed={}", hayro_dir.join(krate).join("Cargo.toml").display());
    }

    let target_dir = out_dir.join("gui-target");

    // Force a fresh relink when link.ld changes (cargo doesn't track it).
    let link_script = gui_dir.join("link.ld");
    let stamp = target_dir.join(".linkld.stamp");
    let need_clean = match (
        fs::metadata(&link_script).and_then(|m| m.modified()),
        fs::metadata(&stamp).and_then(|m| m.modified()),
    ) {
        (Ok(link_m), Ok(stamp_m)) => link_m > stamp_m,
        (Ok(_), Err(_)) => target_dir.exists(),
        _ => false,
    };
    if need_clean {
        let _ = fs::remove_dir_all(&target_dir);
    }

    // Two invocations sharing one target dir:
    //  1. every app except the hard-float ones, for the default soft-float
    //     `x86_64-unknown-none` target (`.cargo/config.toml`);
    //  2. the hard-float apps (Preview: PDF rasterizing is float-heavy, and every
    //     f32 op is a libcall on soft-float) for `targets/x86_64-mikro-hf.json`
    //     (+sse,+sse2). Cargo's per-package `forced-target` panics together with
    //     -Zbuild-std, hence the separate run. The kernel saves/restores each
    //     task's SSE state (kernel/fpu.rs), so Ring-3 SSE is safe.
    const HF_APPS: [&str; 1] = ["preview"];
    let hf_target = gui_dir.join("targets").join("x86_64-mikro-hf.json");
    let gui_cargo = |extra: &[&std::ffi::OsStr]| {
        let mut cmd = Command::new("cargo");
        cmd.arg("build")
            .arg("--release")
            .args(extra)
            .current_dir(&gui_dir)
            .env("PATH", path.clone());
        strip_parent_cargo_env(&mut cmd);
        cmd.env("CARGO_TARGET_DIR", &target_dir);
        let status = cmd.status().expect("failed to invoke cargo for the Rust GUI");
        if !status.success() {
            panic!("MikroOS Rust GUI build failed");
        }
    };
    let (release_dir, hf_release_dir) = match arch {
        Arch::X86_64 => {
            // `--workspace`: the GUI is a workspace — the `mikro-gui` library plus one
            // crate per app. Build them all so every app binary is staged.
            let mut soft: Vec<&std::ffi::OsStr> = vec!["--workspace".as_ref()];
            for app in HF_APPS {
                soft.push("--exclude".as_ref());
                soft.push(app.as_ref());
            }
            gui_cargo(&soft);
            let mut hard: Vec<&std::ffi::OsStr> = vec!["--target".as_ref(), hf_target.as_os_str()];
            for app in HF_APPS {
                hard.push("-p".as_ref());
                hard.push(app.as_ref());
            }
            gui_cargo(&hard);
            (
                target_dir.join("x86_64-unknown-none").join("release"),
                target_dir.join("x86_64-mikro-hf").join("release"),
            )
        }
        Arch::Aarch64 => {
            // `aarch64-unknown-none` is already hard-float (FP/NEON at EL0), so the
            // whole workspace, Preview included, is one invocation.
            gui_cargo(&["--workspace".as_ref(), "--target".as_ref(), "aarch64-unknown-none".as_ref()]);
            let dir = target_dir.join("aarch64-unknown-none").join("release");
            (dir.clone(), dir)
        }
    };
    let _ = fs::write(&stamp, b"");

    for bin in [
        "compositor", "windowd", "inputd", "desktop", "filemanager", "terminal", "settings",
        "greeter", "calculator", "taskmanager", "preview", "notepad", "paint", "camera",
        "notes", "calendar", "reminders", "photos", "diskutil", "systeminfo", "screenshot",
    ] {
        let src = if HF_APPS.contains(&bin) { hf_release_dir.join(bin) } else { release_dir.join(bin) };
        let dst = userspace_dir.join(bin);
        fs::copy(&src, &dst)
            .unwrap_or_else(|e| panic!("failed to stage GUI binary {bin}: {e}"));
        let mut perms = fs::metadata(&dst).expect("stat staged GUI binary").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dst, perms).expect("chmod staged GUI binary");
    }
}

/// Build the Rust (no_std) userland crate under `userland/` and stage its
/// binaries into `userspace/bin/` so the embed scanner picks them up.
fn build_rust_userland(
    arch: Arch,
    root: &Path,
    out_dir: &Path,
    userspace_dir: &Path,
    path: &std::ffi::OsString,
) {
    let userland_dir = root.join("apps").join("bin");
    if !userland_dir.join("Cargo.toml").exists() {
        return;
    }

    watch_dir_recursive(&userland_dir.join("src"));
    // Path dependencies of the userland that the kernel itself does not use
    // (mikro-crypto is already a build-dependency, so it is tracked).
    watch_dir_recursive(&root.join("crates").join("mikro-tls").join("src"));
    watch_dir_recursive(&root.join("crates").join("mikro-tls").join("roots"));
    println!("cargo:rerun-if-changed={}", userland_dir.join("Cargo.toml").display());
    println!("cargo:rerun-if-changed={}", userland_dir.join("link.ld").display());
    println!("cargo:rerun-if-changed={}", userland_dir.join(".cargo/config.toml").display());

    let target_dir = out_dir.join("userland-target");

    // The nested cargo treats `link.ld` only as a linker argument, not a tracked
    // input, so changing the link script alone won't trigger a relink (cargo
    // keeps its fingerprints and reuses the cached binary). When link.ld is
    // newer than our stamp, wipe the whole nested target so the next build links
    // fresh — this is what makes the W^X page-alignment actually reach the
    // embedded binaries. It only fires when link.ld changes (rare).
    let link_script = userland_dir.join("link.ld");
    let stamp = target_dir.join(".linkld.stamp");
    let need_clean = match (
        fs::metadata(&link_script).and_then(|m| m.modified()),
        fs::metadata(&stamp).and_then(|m| m.modified()),
    ) {
        (Ok(link_m), Ok(stamp_m)) => link_m > stamp_m,
        (Ok(_), Err(_)) => target_dir.exists(), // no stamp but a build exists
        _ => false,
    };
    if need_clean {
        let _ = fs::remove_dir_all(&target_dir);
    }

    let mut cmd = Command::new("cargo");
    cmd.arg("build")
        .arg("--release")
        .current_dir(&userland_dir)
        .env("PATH", path.clone())
        .env("CARGO_TARGET_DIR", &target_dir);
    if arch == Arch::Aarch64 {
        cmd.arg("--target").arg("aarch64-unknown-none");
    }

    // Strip parent-build cargo state so the nested build is not polluted by the
    // kernel's RUSTFLAGS / manifest / lock environment.
    strip_parent_cargo_env(&mut cmd);
    // Re-apply our chosen target dir after the CARGO_* purge above.
    cmd.env("CARGO_TARGET_DIR", &target_dir);

    let status = cmd
        .status()
        .expect("failed to invoke cargo for the Rust userland");
    if !status.success() {
        panic!("MikroOS Rust userland build failed");
    }

    // Record that this nested build matches the current link.ld.
    let _ = fs::write(&stamp, b"");

    // Stage built binaries into userspace/bin/ with an executable mode.
    let triple = match arch {
        Arch::X86_64 => "x86_64-unknown-none",
        Arch::Aarch64 => "aarch64-unknown-none",
    };
    let release_dir = target_dir.join(triple).join("release");
    for bin in [
        "edit", "grep", "cat", "ls", "mkdir", "rmdir", "touch", "rm", "mv", "cp", "stat", "wc",
        "head", "tail", "chmod", "which", "ps", "echo", "pwd", "top", "htop", "whoami", "date",
        "kill", "tree", "find", "hexdump", "readlink", "ln", "write", "append", "uname", "uptime",
        "sysinfo", "readelf", "version", "about",
        "ping", "ifconfig", "netstat", "route", "arp", "nslookup", "httpget", "udptest",
        "ping6", "nc", "traceroute",
        "curl", "wget", "keychain", "dmesg",
        "ntpdate", "fw",
        // TLS 1.3 handshake inspector (mikro-tls).
        "tlsdemo",
        // R2: the user-space filesystem server + test client, and the network daemon.
        "fsd", "fstest", "netd",
        // Threads/futex/sync-primitive self-test; scheduler/timer/wait-queue test.
        "threadtest", "schedtest",
        // Log service (drains klog into /var/log/kernel.log) + `env`.
        "logd", "env", "poweroff", "reboot",
    ] {
        let src = release_dir.join(bin);
        let dst = userspace_dir.join(bin);
        fs::copy(&src, &dst)
            .unwrap_or_else(|e| panic!("failed to stage userland binary {bin}: {e}"));
        let mut perms = fs::metadata(&dst)
            .expect("stat staged userland binary")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dst, perms).expect("chmod staged userland binary");
    }
}

/// Parse `rootfs/manifest.toml` into a name -> install-path map. Minimal
/// hand-parser (just `key = "value"` lines, ignoring comments/blanks/`[section]`
/// headers) so the kernel build needs no `toml`/`serde` build-dependency. The
/// install-path *policy* lives in the manifest as data, not as code here.
fn read_install_manifest(root: &Path) -> std::collections::BTreeMap<String, String> {
    let path = root.join("rootfs").join("manifest.toml");
    println!("cargo:rerun-if-changed={}", path.display());
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("read install manifest {}: {e}", path.display()));
    let mut map = std::collections::BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        let value = value.trim().trim_matches('"');
        if !key.is_empty() && !value.is_empty() {
            map.insert(key.to_string(), value.to_string());
        }
    }
    map
}

fn generate_embedded_user_programs(
    root: &Path,
    userspace_dir: &Path,
    out_dir: &Path,
    signing_key: &[u8],
) {
    sha256_self_test();
    let install_map = read_install_manifest(root);
    let mut programs = Vec::new();

    for entry in fs::read_dir(userspace_dir).expect("read built user programs") {
        let entry = entry.expect("read built user program entry");
        let path = entry.path();
        let metadata = entry.metadata().expect("read built user program metadata");

        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains('.') || name == "Makefile" {
            continue;
        }

        // Install-path policy lives in rootfs/manifest.toml; anything not listed
        // there is an ordinary command and installs to /System/bin/<name>.
        let install_path = install_map
            .get(&name)
            .cloned()
            .unwrap_or_else(|| format!("/System/bin/{name}"));
        programs.push((install_path, path));
    }

    programs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut generated = String::from(
        "pub struct EmbeddedUserProgram {\n    pub install_path: &'static str,\n    pub bytes: &'static [u8],\n}\n\npub static EMBEDDED_USER_PROGRAMS: &[EmbeddedUserProgram] = &[\n",
    );

    // Executable-signature manifest: install_path -> HMAC-SHA256(signing_key, bytes).
    // Keyed by the runtime install path, exactly what `kernel::exec_sig` looks up.
    let mut manifest = String::from(
        "pub static EXEC_SIGNATURES: &[(&str, [u8; 32])] = &[\n",
    );

    for (install_path, path) in &programs {
        generated.push_str(&format!(
            "    EmbeddedUserProgram {{ install_path: {:?}, bytes: include_bytes!({:?}) }},\n",
            install_path,
            path.display().to_string()
        ));

        let bytes = fs::read(path)
            .unwrap_or_else(|e| panic!("read {} for signing: {e}", path.display()));
        let mac = hmac_sha256(signing_key, &bytes);
        let mut arr = String::with_capacity(160);
        for byte in &mac { arr.push_str(&format!("0x{:02x},", byte)); }
        manifest.push_str(&format!("    ({:?}, [{}]),\n", install_path, arr));
    }

    generated.push_str("];\n");
    fs::write(out_dir.join("embedded_user_programs.rs"), generated)
        .expect("write embedded user program table");

    manifest.push_str("];\n");
    fs::write(out_dir.join("exec_signatures.rs"), manifest)
        .expect("write executable signature manifest");
}

// ── Executable signing (HMAC-SHA256 manifest) ────────────────────────────────
//
// The SHA-256/HMAC primitives come from the shared `mikro-crypto` crate (a
// build-dependency) — the SAME code `kernel::exec_sig` verifies with at load
// time, so the signer here and the runtime verifier can never diverge.
use mikro_crypto::{hmac_sha256, sha256};

/// Assert the host SHA-256 matches the FIPS 180-4 vector for "abc" so a broken
/// build is caught immediately rather than silently producing bad signatures.
fn sha256_self_test() {
    let want = [
        0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
        0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
        0xf2, 0x00, 0x15, 0xad,
    ];
    assert_eq!(sha256(b"abc"), want, "build.rs SHA-256 self-test failed");
}

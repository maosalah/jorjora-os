//! Kernel Module System
//!
//! Supports loading, unloading, and querying dynamically-registered kernel
//! modules.  In a bare-metal OS without a dynamic linker, "modules" are
//! statically linked but registered at runtime so they can be enabled /
//! disabled / queried as a unit (similar to Linux's built-in modules).
//!
//! A future extension can add ELF `.ko` loading once the ELF loader and
//! dynamic relocation support are complete.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::collections::BTreeMap;
use spin::Mutex;
use lazy_static::lazy_static;

// ============================================================
// Module metadata
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModuleState {
    Unloaded,
    Loading,
    Running,
    Unloading,
    Error,
}

impl core::fmt::Display for ModuleState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ModuleState::Unloaded  => write!(f, "unloaded"),
            ModuleState::Loading   => write!(f, "loading"),
            ModuleState::Running   => write!(f, "running"),
            ModuleState::Unloading => write!(f, "unloading"),
            ModuleState::Error     => write!(f, "error"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModuleInfo {
    pub id:          u32,
    pub name:        String,
    pub version:     String,
    pub description: String,
    pub author:      String,
    pub state:       ModuleState,
    /// Dependencies (list of module names)
    pub depends:     Vec<String>,
    /// Number of other modules holding a reference to this one
    pub ref_count:   u32,
}

// ============================================================
// Module vtable (static dispatch – no dynamic function pointers
// loaded from disk, so there is no TOCTOU risk)
// ============================================================

pub struct ModuleOps {
    /// Called when the module is loaded; returns Ok(()) on success
    pub init:    fn() -> Result<(), &'static str>,
    /// Called when the module is unloaded
    pub cleanup: fn(),
}

// ============================================================
// Module registration entry
// ============================================================

pub struct Module {
    pub info: ModuleInfo,
    pub ops:  ModuleOps,
}

// ============================================================
// Global module registry
// ============================================================

struct ModuleRegistry {
    modules:    BTreeMap<u32, Module>,
    name_index: BTreeMap<String, u32>,
    next_id:    u32,
}

impl ModuleRegistry {
    fn new() -> Self {
        ModuleRegistry {
            modules:    BTreeMap::new(),
            name_index: BTreeMap::new(),
            next_id:    1,
        }
    }
}

lazy_static! {
    static ref REGISTRY: Mutex<ModuleRegistry> = Mutex::new(ModuleRegistry::new());
}

// ============================================================
// Public API
// ============================================================

/// Register a new module (does **not** call init yet).
/// Returns the assigned module ID.
pub fn register(
    name: &str,
    version: &str,
    description: &str,
    author: &str,
    depends: Vec<String>,
    ops: ModuleOps,
) -> u32 {
    let mut reg = REGISTRY.lock();
    let id = reg.next_id;
    reg.next_id += 1;

    let info = ModuleInfo {
        id,
        name:        String::from(name),
        version:     String::from(version),
        description: String::from(description),
        author:      String::from(author),
        state:       ModuleState::Unloaded,
        depends,
        ref_count:   0,
    };

    reg.name_index.insert(info.name.clone(), id);
    reg.modules.insert(id, Module { info, ops });

    crate::serial_println!("[modules] Registered '{}' (id={})", name, id);
    id
}

/// Load (initialise) a module by ID.
pub fn load(id: u32) -> Result<(), &'static str> {
    // Check dependencies first
    let deps: Vec<String> = {
        let reg = REGISTRY.lock();
        match reg.modules.get(&id) {
            None => return Err("module not found"),
            Some(m) => {
                if m.info.state == ModuleState::Running {
                    return Ok(()); // already loaded
                }
                m.info.depends.clone()
            }
        }
    };

    for dep in &deps {
        load_by_name(dep)?;
    }

    // Call init
    let result = {
        let mut reg = REGISTRY.lock();
        let m = reg.modules.get_mut(&id).ok_or("module not found")?;
        m.info.state = ModuleState::Loading;
        (m.ops.init)()
    };

    let mut reg = REGISTRY.lock();
    let m = reg.modules.get_mut(&id).unwrap();
    match result {
        Ok(()) => {
            m.info.state = ModuleState::Running;
            crate::serial_println!("[modules] Loaded '{}' v{}", m.info.name, m.info.version);
            Ok(())
        }
        Err(e) => {
            m.info.state = ModuleState::Error;
            crate::serial_println!("[modules] Error loading '{}': {}", m.info.name, e);
            Err(e)
        }
    }
}

/// Load a module by name.
pub fn load_by_name(name: &str) -> Result<(), &'static str> {
    let id = {
        let reg = REGISTRY.lock();
        reg.name_index.get(name).copied().ok_or("module not found")?
    };
    load(id)
}

/// Unload a module by ID.
pub fn unload(id: u32) -> Result<(), &'static str> {
    {
        let reg = REGISTRY.lock();
        let m = reg.modules.get(&id).ok_or("module not found")?;
        if m.info.ref_count > 0 {
            return Err("module is in use");
        }
        if m.info.state != ModuleState::Running {
            return Err("module is not running");
        }
    }

    let cleanup_fn = {
        let mut reg = REGISTRY.lock();
        let m = reg.modules.get_mut(&id).ok_or("module not found")?;
        m.info.state = ModuleState::Unloading;
        m.ops.cleanup as fn()
    };
    cleanup_fn();

    let mut reg = REGISTRY.lock();
    if let Some(m) = reg.modules.get_mut(&id) {
        m.info.state = ModuleState::Unloaded;
        crate::serial_println!("[modules] Unloaded '{}'", m.info.name);
    }
    Ok(())
}

/// Return a snapshot of all module infos.
pub fn list() -> Vec<ModuleInfo> {
    REGISTRY.lock().modules.values().map(|m| m.info.clone()).collect()
}

/// Get info for a single module by ID.
pub fn info(id: u32) -> Option<ModuleInfo> {
    REGISTRY.lock().modules.get(&id).map(|m| m.info.clone())
}

/// Get info by name.
pub fn info_by_name(name: &str) -> Option<ModuleInfo> {
    let reg = REGISTRY.lock();
    let &id = reg.name_index.get(name)?;
    reg.modules.get(&id).map(|m| m.info.clone())
}

// ============================================================
// Built-in module self-registration helper
// ============================================================

/// Register and immediately load a built-in module (called from init code).
pub fn register_and_load(
    name: &str,
    version: &str,
    description: &str,
    ops: ModuleOps,
) -> Result<u32, &'static str> {
    let id = register(name, version, description, "MikroOS", Vec::new(), ops);
    load(id)?;
    Ok(id)
}

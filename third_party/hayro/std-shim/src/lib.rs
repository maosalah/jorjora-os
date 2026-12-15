//! Minimal `std` facade for no_std + alloc so std-only crates compile unmodified.
#![no_std]
extern crate alloc;

pub use core::{any, array, cell, char, clone, cmp, convert, default, f32, f64, hash, hint, iter,
    marker, mem, num, ops, option, pin, primitive, ptr, result, slice, str, u8, u16, u32, u64, usize, i32, i64};
pub use alloc::{borrow, boxed, fmt, rc, string, vec, format};
pub use core::{assert, assert_eq, assert_ne, debug_assert, debug_assert_eq, debug_assert_ne,
    unreachable, unimplemented, todo, write, writeln, matches, cfg, concat, stringify,
    include_bytes, include_str, env, file, line, column, module_path, format_args};

pub mod error { pub use core::error::*; }
pub mod collections {
    pub use alloc::collections::*;
    pub use hashbrown::{HashMap, HashSet};
    pub mod hash_map { pub use hashbrown::hash_map::*; }
    pub mod hash_set { pub use hashbrown::hash_set::*; }
}
pub mod sync {
    pub use alloc::sync::*;
    pub use core::sync::atomic;
    pub type LazyLock<T, F = fn() -> T> = spin::Lazy<T, F>;
    pub struct Mutex<T: ?Sized>(spin::Mutex<T>);
    impl<T> Mutex<T> { pub const fn new(v: T) -> Self { Self(spin::Mutex::new(v)) } }
    impl<T: ?Sized> Mutex<T> {
        pub fn lock(&self) -> Result<spin::MutexGuard<'_, T>, core::convert::Infallible> { Ok(self.0.lock()) }
    }
    impl<T: ?Sized + core::fmt::Debug> core::fmt::Debug for Mutex<T> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result { f.write_str("Mutex") }
    }
    pub struct OnceLock<T>(spin::Once<T>);
    impl<T> OnceLock<T> {
        pub const fn new() -> Self { Self(spin::Once::new()) }
        pub fn get(&self) -> Option<&T> { self.0.get() }
        pub fn get_or_init<F: FnOnce() -> T>(&self, f: F) -> &T { self.0.call_once(f) }
        pub fn set(&self, v: T) -> Result<(), T> {
            let mut v = Some(v);
            self.0.call_once(|| v.take().unwrap());
            match v { None => Ok(()), Some(v) => Err(v) }
        }
    }
    impl<T> Default for OnceLock<T> { fn default() -> Self { Self::new() } }
    impl<T> From<T> for OnceLock<T> { fn from(v: T) -> Self { Self(spin::Once::initialized(v)) } }
    impl<T: Clone> Clone for OnceLock<T> {
        fn clone(&self) -> Self { match self.get() { Some(v) => Self::from(v.clone()), None => Self::new() } }
    }
    impl<T: core::fmt::Debug> core::fmt::Debug for OnceLock<T> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result { f.debug_tuple("OnceLock").field(&self.get()).finish() }
    }
}
pub mod prelude {
    pub mod rust_2021 {
        pub use core::prelude::rust_2021::*;
        pub use alloc::{boxed::Box, string::{String, ToString}, vec::Vec, borrow::ToOwned, format, vec};
        pub use core_maths::CoreFloat as _;
    }
    pub mod rust_2024 {
        pub use core::prelude::rust_2024::*;
        pub use alloc::{boxed::Box, string::{String, ToString}, vec::Vec, borrow::ToOwned, format, vec};
        pub use core_maths::CoreFloat as _;
    }
    pub mod v1 { pub use super::rust_2021::*; }
}

//! MikroOS shared ABI — the single source of truth for the user/kernel boundary.
//!
//! Pure data: syscall numbers, `#[repr(C)]` boundary structs, and flags/limits.
//! No business logic, no global state, no pointer access. Both rings import the
//! same definitions, so the kernel ABI and the userland/GUI wrappers can never
//! drift apart.
//!
//! Layout is contractual: every boundary struct is `#[repr(C)]` and carries a
//! compile-time `size_of` assertion (see the `static_assert_size!` uses) so any
//! accidental layout change fails the build instead of corrupting the wire format.
#![no_std]
#![allow(clippy::identity_op)]

mod device;
mod fs;
mod gui;
mod net;
mod proc;
mod syscall;

pub use device::*;
pub use fs::*;
pub use gui::*;
pub use net::*;
pub use proc::*;
pub use syscall::*;

/// Assert a type's `size_of` at compile time, naming the type in the panic.
#[macro_export]
macro_rules! static_assert_size {
    ($t:ty, $n:expr) => {
        const _: () = assert!(
            core::mem::size_of::<$t>() == $n,
            concat!("ABI layout drift: size_of::<", stringify!($t), "> != ", stringify!($n)),
        );
    };
}

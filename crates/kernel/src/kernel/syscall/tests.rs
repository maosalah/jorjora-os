//! Syscall integration tests (compiled only under `--features test_mode`, run by
//! `kernel::testing::run_all`). These cover the security-critical boundary checks
//! — user-pointer range validation and path normalization — with negative cases.

use super::copy::is_user_range;
use super::path::normalize_path;
use super::USER_TOP;

/// A null pointer is never a valid user range (guards against NULL-deref
/// style syscall arguments).
pub fn user_range_rejects_null() {
    assert!(!is_user_range(0, 16));
}

/// A range that starts in user space but whose length overflows past
/// `USER_TOP` must be rejected (prevents a malicious length from tricking
/// the kernel into reading kernel memory).
pub fn user_range_rejects_overflow_past_user_top() {
    assert!(!is_user_range(USER_TOP - 8, 4096));
}

/// An integer-overflow length must be rejected rather than wrapping.
pub fn user_range_rejects_integer_overflow() {
    assert!(!is_user_range(0x1000, usize::MAX));
}

/// A fully in-bounds user range is accepted.
pub fn user_range_accepts_in_bounds() {
    assert!(is_user_range(0x1000, 4096));
}

/// Path normalization must collapse `.`/`..` and never escape root, so a
/// `../../../etc` style path cannot traverse above `/`.
pub fn normalize_path_prevents_traversal_above_root() {
    assert_eq!(normalize_path("/../../../etc/passwd"), "/etc/passwd");
    assert_eq!(normalize_path("/a/b/../../.."), "/");
    assert_eq!(normalize_path("/a/./b/"), "/a/b");
}

/// Test registry consumed by `kernel::testing::run_all` under `test_mode`.
pub static TESTS: &[crate::kernel::testing::TestCase] = &[
    ("user_range_rejects_null", user_range_rejects_null),
    ("user_range_rejects_overflow_past_user_top", user_range_rejects_overflow_past_user_top),
    ("user_range_rejects_integer_overflow", user_range_rejects_integer_overflow),
    ("user_range_accepts_in_bounds", user_range_accepts_in_bounds),
    ("normalize_path_prevents_traversal_above_root", normalize_path_prevents_traversal_above_root),
];

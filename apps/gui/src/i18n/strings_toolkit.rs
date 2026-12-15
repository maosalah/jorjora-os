//! UI strings for the toolkit surface: `(key, [English, Français, العربية])`.
//! MUST stay sorted by key (binary search; enforced by a unit test in
//! `strings.rs`) and keys must not repeat a key from another catalog.

pub static STRINGS: &[(&str, [&str; 3])] = &[
    ("clip.empty", ["Clipboard is empty", "Le presse-papiers est vide", "الحافظة فارغة"]),
    ("clip.image", ["Image {}", "Image {}", "صورة {}"]),
    ("clip.truncated", ["Copied the first 8 KiB (clipboard limit)", "Seuls les 8 premiers Kio ont été copiés (limite du presse-papiers)", "نُسخت أول 8 كيلوبايت فقط (حد الحافظة)"]),
    ("list.no_items", ["No items", "Aucun élément", "لا توجد عناصر"]),
];

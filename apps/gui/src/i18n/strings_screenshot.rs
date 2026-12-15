//! UI strings for the Screenshot editor app. Prefix: `shot.` (plus the app
//! name `app.screenshot`). The compositor's capture toolbar / toast strings
//! live in `strings_shell.rs` (`shell.cap_*`).
//! `(key, [English, Français, العربية])` — MUST stay sorted by key (binary
//! search; enforced by a unit test in `strings.rs`) and keys must not repeat
//! a key from another catalog.

pub static STRINGS: &[(&str, [&str; 3])] = &[
    ("app.screenshot", ["Screenshot", "Capture d'écran", "لقطة الشاشة"]),
    ("shot.copied", ["Copied to clipboard", "Copiée dans le presse-papiers", "نُسخت إلى الحافظة"]),
    ("shot.copy", ["Copy", "Copier", "نسخ"]),
    ("shot.copy_failed", ["Couldn't copy the image", "Impossible de copier l'image", "تعذّر نسخ الصورة"]),
    ("shot.crop_apply", ["Apply Crop", "Recadrer", "تطبيق القص"]),
    ("shot.cropped", ["Cropped", "Image recadrée", "تم القص"]),
    ("shot.empty_hint", ["Open an image or paste one from the clipboard.", "Ouvrez une image ou collez-en une depuis le presse-papiers.", "افتح صورة أو الصق واحدة من الحافظة."]),
    ("shot.empty_title", ["No screenshot open", "Aucune capture ouverte", "لا توجد لقطة مفتوحة"]),
    ("shot.fit", ["Fit", "Ajuster", "ملاءمة"]),
    ("shot.no_clip_image", ["The clipboard has no image", "Le presse-papiers ne contient pas d'image", "لا توجد صورة في الحافظة"]),
    ("shot.open", ["Open…", "Ouvrir…", "فتح…"]),
    ("shot.open_failed", ["Couldn't open {}", "Impossible d'ouvrir {}", "تعذّر فتح {}"]),
    ("shot.paste", ["Paste", "Coller", "لصق"]),
    ("shot.redo", ["Redo", "Rétablir", "إعادة"]),
    ("shot.save_as", ["Save As…", "Enregistrer sous…", "حفظ باسم…"]),
    ("shot.save_as_title", ["Save Screenshot", "Enregistrer la capture", "حفظ اللقطة"]),
    ("shot.save_failed", ["Couldn't save {}", "Impossible d'enregistrer {}", "تعذّر حفظ {}"]),
    ("shot.saved_to", ["Saved to {}", "Enregistrée dans {}", "حُفظت في {}"]),
    ("shot.text_size", ["Text size", "Taille du texte", "حجم النص"]),
    ("shot.thickness", ["Thickness", "Épaisseur", "السُمك"]),
    ("shot.tool_arrow", ["Arrow", "Flèche", "سهم"]),
    ("shot.tool_blur", ["Pixelate", "Pixeliser", "تمويه بالبكسلات"]),
    ("shot.tool_crop", ["Crop", "Recadrer", "قص"]),
    ("shot.tool_ellipse", ["Ellipse", "Ellipse", "شكل بيضاوي"]),
    ("shot.tool_highlight", ["Highlighter", "Surligneur", "قلم تمييز"]),
    ("shot.tool_line", ["Line", "Ligne", "خط"]),
    ("shot.tool_pen", ["Pen", "Crayon", "قلم"]),
    ("shot.tool_rect", ["Rectangle", "Rectangle", "مستطيل"]),
    ("shot.tool_select", ["Select", "Sélection", "تحديد"]),
    ("shot.tool_step", ["Numbered Step", "Étape numérotée", "خطوة مرقّمة"]),
    ("shot.tool_text", ["Text", "Texte", "نص"]),
    ("shot.undo", ["Undo", "Annuler", "تراجع"]),
];

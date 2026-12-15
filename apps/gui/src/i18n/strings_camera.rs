//! UI strings for the Camera app and camera errors. Prefix: `cam.`.
//! `(key, [English, Français, العربية])` — MUST stay sorted by key (binary
//! search; enforced by a unit test in `strings.rs`) and keys must not repeat
//! a key from another catalog.

pub static STRINGS: &[(&str, [&str; 3])] = &[
    ("app.camera", ["Camera", "Caméra", "الكاميرا"]),
    ("cam.busy", ["The camera is in use by another app", "La caméra est utilisée par une autre app", "الكاميرا قيد الاستخدام في تطبيق آخر"]),
    ("cam.busy_hint", ["Close the other app, then try again.", "Fermez l'autre app, puis réessayez.", "أغلق التطبيق الآخر ثم حاول مجددًا."]),
    ("cam.denied", ["Camera access is limited to the signed-in user", "L'accès à la caméra est réservé à l'utilisateur connecté", "الوصول إلى الكاميرا مقتصر على المستخدم المسجَّل دخوله"]),
    ("cam.error", ["The camera isn't responding", "La caméra ne répond pas", "الكاميرا لا تستجيب"]),
    ("cam.error_hint", ["Unplug it and plug it back in, or press Retry.", "Débranchez-la puis rebranchez-la, ou appuyez sur Réessayer.", "افصلها ثم أعد توصيلها، أو اضغط إعادة المحاولة."]),
    ("cam.fps", ["{} fps", "{} i/s", "{} إطار/ث"]),
    ("cam.mirror", ["Mirror", "Miroir", "مرآة"]),
    ("cam.mirror_tip", ["Mirror the preview (M)", "Aperçu en miroir (M)", "عكس المعاينة (M)"]),
    ("cam.no_camera", ["No camera connected", "Aucune caméra connectée", "لا توجد كاميرا متصلة"]),
    ("cam.no_camera_hint", ["Plug in a USB webcam — it's detected automatically.", "Branchez une webcam USB : elle est détectée automatiquement.", "وصّل كاميرا ويب USB، وسيتم اكتشافها تلقائيًا."]),
    ("cam.photo_saved", ["Photo saved", "Photo enregistrée", "تم حفظ الصورة"]),
    ("cam.retry", ["Retry", "Réessayer", "إعادة المحاولة"]),
    ("cam.save_failed", ["Couldn't save the photo", "Impossible d'enregistrer la photo", "تعذّر حفظ الصورة"]),
    ("cam.saved_to", ["Saved to {}", "Enregistrée dans {}", "حُفظت في {}"]),
    ("cam.shutter_tip", ["Take a photo (Space)", "Prendre une photo (Espace)", "التقاط صورة (مسافة)"]),
    ("cam.starting", ["Starting the camera…", "Démarrage de la caméra…", "جارٍ تشغيل الكاميرا…"]),
    ("cam.undecodable", ["This frame couldn't be decoded", "Cette image n'a pas pu être décodée", "تعذّر فك ترميز هذا الإطار"]),
];

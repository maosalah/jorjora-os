//! The shell UI string catalog: `(key, [English, Français, العربية])`.
//!
//! Pure data (host-testable). Keys are dotted, grouped by surface; the table
//! MUST stay sorted by key (binary search — enforced by a unit test). Values
//! may contain one `{}` placeholder, filled by `i18n::trf`.

use super::locale::Locale;

pub static STRINGS: &[(&str, [&str; 3])] = &[
    ("app.calculator", ["Calculator", "Calculatrice", "الآلة الحاسبة"]),
    ("app.files", ["Files", "Fichiers", "الملفات"]),
    ("app.network", ["Network", "Réseau", "الشبكة"]),
    ("app.notepad", ["Notepad", "Bloc-notes", "المفكرة"]),
    ("app.paint", ["Paint", "Dessin", "الرسّام"]),
    ("app.preview", ["Preview", "Aperçu", "المعاينة"]),
    ("app.settings", ["Settings", "Paramètres", "الإعدادات"]),
    ("app.taskmanager", ["System Monitor", "Moniteur système", "مراقب النظام"]),
    ("app.terminal", ["Terminal", "Terminal", "الطرفية"]),
    ("app.widgets", ["Widgets", "Widgets", "الأدوات"]),
    ("common.apply", ["Apply", "Appliquer", "تطبيق"]),
    ("common.cancel", ["Cancel", "Annuler", "إلغاء"]),
    ("common.close", ["Close", "Fermer", "إغلاق"]),
    ("common.default", ["Default", "Par défaut", "افتراضي"]),
    ("common.no", ["No", "Non", "لا"]),
    ("common.none", ["None", "Aucun", "لا شيء"]),
    ("common.off", ["Off", "Désactivé", "متوقف"]),
    ("common.ok", ["OK", "OK", "موافق"]),
    ("common.on", ["On", "Activé", "مُفعّل"]),
    ("common.open", ["Open", "Ouvrir", "فتح"]),
    ("common.save", ["Save", "Enregistrer", "حفظ"]),
    ("common.search", ["Search", "Rechercher", "بحث"]),
    ("common.unavailable", ["Unavailable", "Indisponible", "غير متاح"]),
    ("common.yes", ["Yes", "Oui", "نعم"]),
    ("greeter.back", ["Back", "Retour", "رجوع"]),
    ("greeter.confirm_password", ["Confirm your new password", "Confirmez votre nouveau mot de passe", "أكّد كلمة المرور الجديدة"]),
    ("greeter.create_password", ["Create a password for this account", "Créez un mot de passe pour ce compte", "أنشئ كلمة مرور لهذا الحساب"]),
    ("greeter.enter_password", ["Enter your password", "Saisissez votre mot de passe", "أدخل كلمة المرور"]),
    ("greeter.good_afternoon", ["Good afternoon", "Bon après-midi", "طاب يومك"]),
    ("greeter.good_evening", ["Good evening", "Bonsoir", "مساء الخير"]),
    ("greeter.good_morning", ["Good morning", "Bonjour", "صباح الخير"]),
    ("greeter.guest", ["Guest", "Invité", "ضيف"]),
    ("greeter.guest_unavailable", ["Guest session unavailable", "Session invité indisponible", "جلسة الضيف غير متاحة"]),
    ("greeter.incorrect", ["Incorrect password, try again", "Mot de passe incorrect, réessayez", "كلمة المرور غير صحيحة، حاول مرة أخرى"]),
    ("greeter.keyboard_hint", ["Use the arrow keys to choose, Enter to continue", "Flèches pour choisir, Entrée pour continuer", "استخدم الأسهم للاختيار وزر الإدخال للمتابعة"]),
    ("greeter.language", ["Language", "Langue", "اللغة"]),
    ("greeter.locked", ["Too many attempts — try again in {}s", "Trop de tentatives — réessayez dans {} s", "محاولات كثيرة جدًا — أعد المحاولة بعد {} ث"]),
    ("greeter.mismatch", ["Passwords didn't match, try again", "Les mots de passe ne correspondent pas, réessayez", "كلمتا المرور غير متطابقتين، حاول مرة أخرى"]),
    ("greeter.password", ["Password", "Mot de passe", "كلمة المرور"]),
    ("greeter.remember", ["Remember me", "Se souvenir de moi", "تذكّرني"]),
    ("greeter.select_user", ["Select your user", "Choisissez votre utilisateur", "اختر المستخدم"]),
    ("greeter.session_locked", ["Another user's session is locked", "La session d'un autre utilisateur est verrouillée", "جلسة مستخدم آخر مقفلة"]),
    ("greeter.set_failed", ["Couldn't set the password", "Impossible de définir le mot de passe", "تعذّر تعيين كلمة المرور"]),
    ("greeter.signing_in", ["Signing in", "Connexion en cours", "جارٍ تسجيل الدخول"]),
    ("greeter.temporary_session", ["Temporary session", "Session temporaire", "جلسة مؤقتة"]),
    ("greeter.too_short", ["Use at least 6 characters", "Utilisez au moins 6 caractères", "استخدم 6 أحرف على الأقل"]),
    ("launcher.all_apps", ["All apps", "Toutes les applications", "كل التطبيقات"]),
    ("launcher.no_results", ["No results", "Aucun résultat", "لا توجد نتائج"]),
    ("launcher.pinned", ["Pinned", "Épinglées", "المثبّتة"]),
    ("launcher.recent", ["Recent", "Récents", "الأخيرة"]),
    ("launcher.search", ["Search apps", "Rechercher des applications", "ابحث عن التطبيقات"]),
    ("power.lock", ["Lock", "Verrouiller", "قفل"]),
    ("power.logout", ["Log Out", "Se déconnecter", "تسجيل الخروج"]),
    ("power.restart", ["Restart", "Redémarrer", "إعادة التشغيل"]),
    ("power.shutdown", ["Shut Down", "Éteindre", "إيقاف التشغيل"]),
    ("power.sleep", ["Sleep", "Veille", "سكون"]),
    ("power.title", ["Power", "Alimentation", "الطاقة"]),
    ("settings.accent_color", ["Accent color", "Couleur d'accentuation", "لون التمييز"]),
    ("settings.accounts", ["Accounts", "Comptes", "الحسابات"]),
    ("settings.alerts", ["Alerts", "Alertes", "التنبيهات"]),
    ("settings.audio", ["Audio", "Audio", "الصوت"]),
    ("settings.battery", ["Battery", "Batterie", "البطارية"]),
    ("settings.blinking_cursor", ["Blinking cursor", "Curseur clignotant", "مؤشر وامض"]),
    ("settings.click_sounds", ["Click sounds", "Sons des clics", "أصوات النقر"]),
    ("settings.configuration", ["Configuration", "Configuration", "التهيئة"]),
    ("settings.connected", ["Connected", "Connecté", "متصل"]),
    ("settings.connections", ["Connections", "Connexions", "الاتصالات"]),
    ("settings.cursor", ["Cursor", "Curseur", "المؤشر"]),
    ("settings.cursor_clicking", ["Cursor & clicking", "Curseur et clics", "المؤشر والنقر"]),
    ("settings.cursor_speed", ["Cursor speed", "Vitesse du curseur", "سرعة المؤشر"]),
    ("settings.data", ["Data", "Données", "البيانات"]),
    ("settings.default_gateway", ["Default gateway", "Passerelle par défaut", "البوابة الافتراضية"]),
    ("settings.desktop_wallpaper", ["Desktop wallpaper", "Fond d'écran du bureau", "خلفية سطح المكتب"]),
    ("settings.disconnected", ["Disconnected", "Déconnecté", "غير متصل"]),
    ("settings.disk", ["Disk", "Disque", "القرص"]),
    ("settings.display", ["Display", "Affichage", "الشاشة"]),
    ("settings.dns_server", ["DNS server", "Serveur DNS", "خادم DNS"]),
    ("settings.edit_ip", ["Edit IP settings", "Modifier les paramètres IP", "تعديل إعدادات IP"]),
    ("settings.files_folders", ["Files and folders", "Fichiers et dossiers", "الملفات والمجلدات"]),
    ("settings.font", ["Font", "Police", "الخط"]),
    ("settings.fonts", ["Fonts", "Polices", "الخطوط"]),
    ("settings.free", ["Free", "Libre", "متاح"]),
    ("settings.gateway", ["Gateway", "Passerelle", "البوابة"]),
    ("settings.ip_address", ["IP address", "Adresse IP", "عنوان IP"]),
    ("settings.kernel", ["Kernel", "Noyau", "النواة"]),
    ("settings.kernel_heap", ["Kernel heap", "Tas du noyau", "كومة النواة"]),
    ("settings.language", ["Language", "Langue", "اللغة"]),
    ("settings.language_hint", ["Applied now. Apps that are already open switch language when reopened.", "Appliqué. Les applications déjà ouvertes changent de langue à leur réouverture.", "طُبّق الآن. تتغير لغة التطبيقات المفتوحة عند إعادة فتحها."]),
    ("settings.larger_text", ["Larger text in Settings", "Texte plus grand dans les Paramètres", "نص أكبر في الإعدادات"]),
    ("settings.mac_address", ["MAC address", "Adresse MAC", "عنوان MAC"]),
    ("settings.manual", ["Manual", "Manuel", "يدوي"]),
    ("settings.memory", ["Memory", "Mémoire", "الذاكرة"]),
    ("settings.memory_in_use", ["Memory in use", "Mémoire utilisée", "الذاكرة المستخدمة"]),
    ("settings.mute", ["Mute", "Muet", "كتم الصوت"]),
    ("settings.muted", ["Muted", "Coupé", "مكتوم"]),
    ("settings.no_accounts", ["No accounts visible", "Aucun compte visible", "لا توجد حسابات ظاهرة"]),
    ("settings.no_interfaces", ["No network interfaces found", "Aucune interface réseau trouvée", "لم يُعثر على واجهات شبكة"]),
    ("settings.no_wireless", ["No wireless adapter detected", "Aucun adaptateur sans fil détecté", "لم يُكتشف محوّل لاسلكي"]),
    ("settings.notification_sounds", ["Notification sounds", "Sons des notifications", "أصوات الإشعارات"]),
    ("settings.notify_new_sound", ["Play a sound for new notifications", "Émettre un son pour les nouvelles notifications", "تشغيل صوت عند وصول إشعارات جديدة"]),
    ("settings.output", ["Output", "Sortie", "الإخراج"]),
    ("settings.password", ["Password", "Mot de passe", "كلمة المرور"]),
    ("settings.play_test_sound", ["Play test sound", "Jouer un son de test", "تشغيل صوت تجريبي"]),
    ("settings.present", ["Present", "Présente", "موجودة"]),
    ("settings.processes", ["Processes", "Processus", "العمليات"]),
    ("settings.reduce_motion", ["Reduce motion", "Réduire les animations", "تقليل الحركة"]),
    ("settings.region_example", ["Example date format for this region", "Exemple de format de date pour cette région", "مثال على تنسيق التاريخ لهذه المنطقة"]),
    ("settings.region_format", ["Region format", "Format régional", "تنسيق المنطقة"]),
    ("settings.renew_lease", ["Renew lease", "Renouveler le bail", "تجديد عنوان DHCP"]),
    ("settings.repeat_delay", ["Repeat delay", "Délai de répétition", "مهلة التكرار"]),
    ("settings.repeat_rate", ["Repeat rate", "Vitesse de répétition", "معدل التكرار"]),
    ("settings.resolution", ["Resolution", "Résolution", "الدقة"]),
    ("settings.scale", ["Scale", "Échelle", "التحجيم"]),
    ("settings.scroll_speed", ["Scroll speed", "Vitesse de défilement", "سرعة التمرير"]),
    ("settings.signed_in_as", ["Signed in as", "Connecté en tant que", "مسجّل الدخول باسم"]),
    ("settings.status", ["Status", "État", "الحالة"]),
    ("settings.subnet_mask", ["Subnet mask", "Masque de sous-réseau", "قناع الشبكة الفرعية"]),
    ("settings.tab.about", ["About", "À propos", "حول"]),
    ("settings.tab.accessibility", ["Accessibility", "Accessibilité", "إمكانية الوصول"]),
    ("settings.tab.appearance", ["Appearance", "Apparence", "المظهر"]),
    ("settings.tab.datetime", ["Date & Time", "Date et heure", "التاريخ والوقت"]),
    ("settings.tab.display", ["Display", "Affichage", "الشاشة"]),
    ("settings.tab.keyboard", ["Keyboard", "Clavier", "لوحة المفاتيح"]),
    ("settings.tab.language", ["Language & Region", "Langue et région", "اللغة والمنطقة"]),
    ("settings.tab.mouse", ["Mouse", "Souris", "الفأرة"]),
    ("settings.tab.network", ["Network", "Réseau", "الشبكة"]),
    ("settings.tab.notifications", ["Notifications", "Notifications", "الإشعارات"]),
    ("settings.tab.sound", ["Sound", "Son", "الصوت"]),
    ("settings.tab.storage", ["Storage", "Stockage", "التخزين"]),
    ("settings.tab.theme", ["Theme", "Thème", "السمة"]),
    ("settings.tab.users", ["Users", "Utilisateurs", "المستخدمون"]),
    ("settings.tab.wallpaper", ["Wallpaper", "Fond d'écran", "الخلفية"]),
    ("settings.text_size", ["Text size", "Taille du texte", "حجم النص"]),
    ("settings.time_format", ["Time format", "Format de l'heure", "تنسيق الوقت"]),
    ("settings.time_zone", ["Time zone", "Fuseau horaire", "المنطقة الزمنية"]),
    ("settings.title", ["Settings", "Paramètres", "الإعدادات"]),
    ("settings.traffic", ["Traffic", "Trafic", "حركة البيانات"]),
    ("settings.uptime", ["Uptime", "Temps de fonctionnement", "مدة التشغيل"]),
    ("settings.version", ["Version", "Version", "الإصدار"]),
    ("settings.volume", ["Volume", "Volume", "مستوى الصوت"]),
    ("settings.you", ["You", "Vous", "أنت"]),
    ("tray.battery", ["Battery", "Batterie", "البطارية"]),
    ("tray.calendar", ["Calendar", "Calendrier", "التقويم"]),
    ("tray.charging", ["Charging", "En charge", "قيد الشحن"]),
    ("tray.clear_all", ["Clear all", "Tout effacer", "مسح الكل"]),
    ("tray.connected", ["Connected", "Connecté", "متصل"]),
    ("tray.disconnected", ["Disconnected", "Déconnecté", "غير متصل"]),
    ("tray.mute", ["Mute", "Muet", "كتم الصوت"]),
    ("tray.network", ["Network", "Réseau", "الشبكة"]),
    ("tray.no_notifications", ["No new notifications", "Aucune nouvelle notification", "لا توجد إشعارات جديدة"]),
    ("tray.notifications", ["Notifications", "Notifications", "الإشعارات"]),
    ("tray.today", ["Today", "Aujourd'hui", "اليوم"]),
    ("tray.volume", ["Volume", "Volume", "مستوى الصوت"]),
];

/// Every catalog: the shell table above plus the per-surface tables (each
/// sorted by key; keys are unique across all of them — enforced by tests).
pub static TABLES: &[&[(&str, [&str; 3])]] = &[
    STRINGS,
    super::strings_toolkit::STRINGS,
    super::strings_settings::STRINGS,
    super::strings_files::STRINGS,
    super::strings_apps::STRINGS,
    super::strings_shell::STRINGS,
    super::strings_sysmon::STRINGS,
    super::strings_term::STRINGS,
    super::strings_misc::STRINGS,
    super::strings_paint::STRINGS,
    super::strings_notepad::STRINGS,
    super::strings_camera::STRINGS,
    super::strings_accounts::STRINGS,
    super::strings_preview::STRINGS,
    super::strings_notes::STRINGS,
    super::strings_calendar::STRINGS,
    super::strings_reminders::STRINGS,
    super::strings_photos::STRINGS,
    super::strings_diskutil::STRINGS,
    super::strings_sysinfo::STRINGS,
    super::strings_screenshot::STRINGS,
];

/// Look up `key` for `loc`; falls back to English, then `None`.
pub fn lookup(key: &str, loc: Locale) -> Option<&'static str> {
    for table in TABLES {
        if let Ok(i) = table.binary_search_by(|e| e.0.cmp(key)) {
            let row = &table[i].1;
            let v = row[loc.index()];
            return Some(if v.is_empty() { row[0] } else { v });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_sorted_and_unique() {
        for table in TABLES {
            for w in table.windows(2) {
                assert!(w[0].0 < w[1].0, "unsorted or duplicate key: {} / {}", w[0].0, w[1].0);
            }
        }
        let mut all: alloc::vec::Vec<&str> = TABLES.iter().flat_map(|t| t.iter().map(|e| e.0)).collect();
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n, "a key appears in two catalogs");
    }

    #[test]
    fn every_row_translated() {
        for (k, row) in TABLES.iter().flat_map(|t| t.iter()) {
            for v in row {
                assert!(!v.is_empty(), "missing translation for {k}");
            }
            // Placeholders must agree across languages.
            let n = row[0].matches("{}").count();
            assert!(row.iter().all(|v| v.matches("{}").count() == n), "placeholder mismatch in {k}");
        }
    }

    #[test]
    fn lookups() {
        assert_eq!(lookup("power.shutdown", Locale::Fr), Some("Éteindre"));
        assert_eq!(lookup("power.shutdown", Locale::Ar), Some("إيقاف التشغيل"));
        assert_eq!(lookup("settings.tab.about", Locale::En), Some("About"));
        assert_eq!(lookup("no.such.key", Locale::En), None);
    }
}

//! UI strings for the user accounts (create/delete users, avatars) shown by the greeter. Prefix: `acct.`.
//! `(key, [English, Français, العربية])` — MUST stay sorted by key (binary
//! search; enforced by a unit test in `strings.rs`) and keys must not repeat
//! a key from another catalog.
//!
//! The `acct.err_*` keys are what `sys::user_error_key(errno)` returns for the
//! account syscalls' failures (`user_create` / `user_delete` /
//! `user_set_avatar`), so any UI can show a translated reason.

pub static STRINGS: &[(&str, [&str; 3])] = &[
    ("acct.err_avatar_invalid", [
        "That picture can't be used (PNG up to 1024×1024 only).",
        "Cette image ne peut pas être utilisée (PNG jusqu’à 1024×1024 uniquement).",
        "لا يمكن استخدام هذه الصورة (PNG حتى 1024×1024 فقط).",
    ]),
    ("acct.err_avatar_too_big", [
        "That picture is too large (256 KB maximum).",
        "Cette image est trop volumineuse (256 Ko maximum).",
        "هذه الصورة كبيرة جدًا (256 كيلوبايت كحد أقصى).",
    ]),
    ("acct.err_denied", [
        "You need administrator rights to do this.",
        "Vous devez être administrateur pour effectuer cette action.",
        "تحتاج إلى صلاحيات المسؤول للقيام بذلك.",
    ]),
    ("acct.err_exists", [
        "An account with that name already exists.",
        "Un compte portant ce nom existe déjà.",
        "يوجد حساب بهذا الاسم بالفعل.",
    ]),
    ("acct.err_failed", [
        "The account change failed.",
        "La modification du compte a échoué.",
        "فشل تعديل الحساب.",
    ]),
    ("acct.err_full", [
        "No more accounts can be created.",
        "Impossible de créer d’autres comptes.",
        "لا يمكن إنشاء المزيد من الحسابات.",
    ]),
    ("acct.err_in_use", [
        "You can't delete the account that is signed in.",
        "Impossible de supprimer le compte actuellement connecté.",
        "لا يمكنك حذف الحساب المسجَّل دخوله حاليًا.",
    ]),
    ("acct.err_invalid", [
        "Use 1–31 lowercase letters, digits, _ or -, starting with a letter, and a password of at least 6 characters.",
        "Utilisez 1 à 31 lettres minuscules, chiffres, _ ou -, en commençant par une lettre, et un mot de passe d’au moins 6 caractères.",
        "استخدم من 1 إلى 31 حرفًا لاتينيًا صغيرًا أو رقمًا أو _ أو -، يبدأ بحرف، وكلمة مرور من 6 أحرف على الأقل.",
    ]),
    ("acct.err_not_found", [
        "That account no longer exists.",
        "Ce compte n’existe plus.",
        "هذا الحساب لم يعد موجودًا.",
    ]),
];

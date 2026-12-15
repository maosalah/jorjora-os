//! User & Authentication Manager - MikroOS
//!
//! Provides:
//!  - User accounts (uid, username, password hash, groups, home dir)
//!  - Session management (who is logged in, current uid for the shell)
//!  - Permission checking helpers (is_root, has_priv)
//!  - Password hashing (simple djb2-based — not production-quality but
//!    adequate for a hobby OS without a crypto library)

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::format;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;
use lazy_static::lazy_static;

/// Pure validation rules for account management (names, passwords, avatar
/// PNG headers) — host-testable, no kernel state.
#[path = "account_rules.rs"]
pub mod rules;

/// Whether an interactive login has succeeded this boot. The bootstrap root
/// session exists for kernel-context FS/boot work, but it is *not* authenticated;
/// the GUI greeter and console login gate consult this flag to decide whether to
/// demand credentials. Set by `login`, cleared by `logout`.
static AUTHENTICATED: AtomicBool = AtomicBool::new(false);

/// The authenticated session's uid/gid, mirrored into lock-free atomics so the
/// security layer can consult the logged-in identity without taking the user
/// manager lock (avoids lock-order coupling with the security lock). Valid only
/// while `AUTHENTICATED` is true.
static SESSION_UID: AtomicU32 = AtomicU32::new(0);
static SESSION_GID: AtomicU32 = AtomicU32::new(0);
/// The logged-in user's role (Privilege) as a numeric level, for RBAC.
static SESSION_PRIV: AtomicU32 = AtomicU32::new(0);

/// True once a user has interactively authenticated this boot.
pub fn is_authenticated() -> bool {
    AUTHENTICATED.load(Ordering::SeqCst)
}

/// The logged-in user's `(uid, gid, role)` if a real interactive login has
/// happened, else `None` (only the bootstrap root session exists). Lock-free —
/// drives the "GUI apps run as the logged-in user with that user's role
/// capabilities" RBAC policy in the security layer.
pub fn authenticated_identity() -> Option<(u32, u32, Privilege)> {
    if AUTHENTICATED.load(Ordering::SeqCst) {
        Some((
            SESSION_UID.load(Ordering::SeqCst),
            SESSION_GID.load(Ordering::SeqCst),
            Privilege::from_u8(SESSION_PRIV.load(Ordering::SeqCst) as u8),
        ))
    } else {
        None
    }
}

// ── Types ─────────────────────────────────────────────────────────────────────

pub type UserId  = u32;
pub type GroupId = u32;

/// The temporary guest session's uid/gid. The guest is NOT an entry in the
/// account table: it can't be logged into with a password, can't be given one
/// (`set_initial_password` finds no such user), and is never written to
/// `/etc/shadow`. Only `login_guest` (the `guest_login` syscall,
/// `LOGIN_AGENT`-gated) opens it.
pub const GUEST_UID: UserId = 65534;
/// The guest's temporary home: recreated empty at every guest login and
/// deleted when the guest session ends.
pub const GUEST_HOME: &str = "/tmp/guest";

// ── Password hashing ──────────────────────────────────────────────────────────

/// PBKDF2-HMAC-SHA256 iteration count. A balance between brute-force resistance
/// and interactive-login responsiveness on emulated hardware in a debug build
/// (the SHA-256 here is a plain software implementation). Still a salted KDF —
/// vastly stronger than the previous unsalted djb2 — just with a modest cost.
const PBKDF2_ITERATIONS: u32 = 4_096;
/// Salt length in bytes.
const SALT_LEN: usize = 16;

/// Generate a random 16-byte salt from the hardware entropy source.
fn generate_salt() -> [u8; SALT_LEN] {
    let mut salt = [0u8; SALT_LEN];
    let a = crate::kernel::aslr::entropy64().to_le_bytes();
    let b = crate::kernel::aslr::entropy64().to_le_bytes();
    salt[..8].copy_from_slice(&a);
    salt[8..].copy_from_slice(&b);
    salt
}

/// Salted password hash using PBKDF2-HMAC-SHA256, returned as a lowercase hex
/// string of the 32-byte derived key. Replaces the old non-cryptographic djb2
/// hash; the per-user salt defeats rainbow tables and the KDF cost slows
/// brute-forcing.
fn hash_password(password: &str, salt: &[u8; SALT_LEN]) -> String {
    let mut out = [0u8; 32];
    crate::servers::encrypt::pbkdf2_sha256(
        password.as_bytes(),
        salt,
        PBKDF2_ITERATIONS,
        &mut out,
    );
    let mut s = String::with_capacity(64);
    for b in out.iter() {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

// ── Privilege level ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Privilege {
    Guest   = 0,
    User    = 1,
    Admin   = 2,
    Root    = 3,
}

impl Privilege {
    /// Decode a privilege from its numeric level (for the lock-free session role
    /// atomic); anything out of range is treated as the least-privileged Guest.
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Privilege::User,
            2 => Privilege::Admin,
            3 => Privilege::Root,
            _ => Privilege::Guest,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Privilege::Guest => "guest",
            Privilege::User  => "user",
            Privilege::Admin => "admin",
            Privilege::Root  => "root",
        }
    }
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "guest"  => Some(Privilege::Guest),
            "user"   => Some(Privilege::User),
            "admin"  => Some(Privilege::Admin),
            "root"   => Some(Privilege::Root),
            _        => None,
        }
    }
}

// ── File permissions (rwx model) ─────────────────────────────────────────────

/// Unix-style rwxrwxrwx permission bits (stored as u16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilePerm(pub u16);

impl FilePerm {
    // Constructor helpers
    pub const fn new(owner_rwx: u8, group_rwx: u8, other_rwx: u8) -> Self {
        FilePerm(
            ((owner_rwx as u16 & 0x7) << 6)
            | ((group_rwx as u16 & 0x7) << 3)
            | (other_rwx as u16 & 0x7),
        )
    }
    /// Default: rw-r--r--  (0o644)
    pub const DEFAULT_FILE: Self = FilePerm::new(6, 4, 4);
    /// Default directory: rwxr-xr-x (0o755)
    pub const DEFAULT_DIR:  Self = FilePerm::new(7, 5, 5);
    /// Executable: rwxr-xr-x (0o755)
    pub const EXEC:         Self = FilePerm::new(7, 5, 5);

    pub fn owner_read(self)  -> bool { (self.0 >> 8) & 1 != 0 }
    pub fn owner_write(self) -> bool { (self.0 >> 7) & 1 != 0 }
    pub fn owner_exec(self)  -> bool { (self.0 >> 6) & 1 != 0 }
    pub fn group_read(self)  -> bool { (self.0 >> 5) & 1 != 0 }
    pub fn group_write(self) -> bool { (self.0 >> 4) & 1 != 0 }
    pub fn group_exec(self)  -> bool { (self.0 >> 3) & 1 != 0 }
    pub fn other_read(self)  -> bool { (self.0 >> 2) & 1 != 0 }
    pub fn other_write(self) -> bool { (self.0 >> 1) & 1 != 0 }
    pub fn other_exec(self)  -> bool { self.0       & 1 != 0 }

    /// Octal representation string e.g. "755"
    pub fn octal_str(self) -> String {
        let o = (self.0 >> 6) & 0x7;
        let g = (self.0 >> 3) & 0x7;
        let w = self.0        & 0x7;
        format!("{}{}{}", o, g, w)
    }

    /// rwxrwxrwx display string
    pub fn display(self) -> String {
        let bits = [
            self.owner_read(), self.owner_write(), self.owner_exec(),
            self.group_read(), self.group_write(), self.group_exec(),
            self.other_read(), self.other_write(), self.other_exec(),
        ];
        let chars = [b'r', b'w', b'x', b'r', b'w', b'x', b'r', b'w', b'x'];
        let s: Vec<u8> = bits.iter().zip(chars.iter())
            .map(|(&set, &ch)| if set { ch } else { b'-' })
            .collect();
        String::from_utf8(s).unwrap_or_else(|_| String::from("---------"))
    }

    /// Parse from octal string ("755", "644", etc.)
    pub fn from_octal(s: &str) -> Option<Self> {
        let n = u16::from_str_radix(s, 8).ok()?;
        if n > 0o777 { return None; }
        Some(FilePerm(n))
    }

    /// Check if `uid`/`gid` can perform `mode` on a file owned by `owner_uid`/`owner_gid`.
    pub fn check(
        self,
        uid: UserId, gid: GroupId,
        owner_uid: UserId, owner_gid: GroupId,
        read: bool, write: bool, exec: bool,
    ) -> bool {
        // Root bypasses all checks.
        if uid == 0 { return true; }

        let (r, w, x) = if uid == owner_uid {
            (self.owner_read(), self.owner_write(), self.owner_exec())
        } else if gid == owner_gid {
            (self.group_read(), self.group_write(), self.group_exec())
        } else {
            (self.other_read(), self.other_write(), self.other_exec())
        };

        (!read || r) && (!write || w) && (!exec || x)
    }
}

// ── Group ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Group {
    pub gid:     GroupId,
    pub name:    String,
    pub members: Vec<UserId>,
}

// ── User account ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct User {
    pub uid:        UserId,
    pub username:   String,
    pub password_hash: String,
    /// Per-user random salt for the password hash.
    pub salt:       [u8; SALT_LEN],
    pub privilege:  Privilege,
    pub primary_gid: GroupId,
    pub home_dir:   String,
    pub shell:      String,
    pub locked:     bool,
}

impl User {
    /// Whether this account has a password set (empty stored hash = unset).
    pub fn has_password(&self) -> bool {
        !self.password_hash.is_empty()
    }

    /// Verify a plaintext password against the stored salted hash.
    ///
    /// An empty stored hash is the "no password set" sentinel — only an empty
    /// password matches, and crucially no PBKDF2 runs. This keeps boot and
    /// fresh-disk logins instant (no key derivation for blank accounts) while
    /// real passwords still go through the salted KDF.
    pub fn verify_password(&self, password: &str) -> bool {
        if self.locked { return false; }
        if self.password_hash.is_empty() {
            return password.is_empty();
        }
        // Constant-time-ish compare of equal-length hex strings.
        let candidate = hash_password(password, &self.salt);
        if candidate.len() != self.password_hash.len() {
            return false;
        }
        let mut diff = 0u8;
        for (a, b) in candidate.bytes().zip(self.password_hash.bytes()) {
            diff |= a ^ b;
        }
        diff == 0
    }
}

// ── Session (who is logged in) ────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Session {
    pub uid:       UserId,
    /// Effective uid — 0 while a sudo elevation is active.
    pub euid:      UserId,
    pub username:  String,
    pub privilege: Privilege,
    /// Current working directory for shell use.
    pub cwd: String,
}

impl Session {
    /// True when running with root-effective privileges (uid 0 or active sudo).
    pub fn is_root(&self) -> bool { self.euid == 0 }
    pub fn can_admin(&self) -> bool { self.privilege >= Privilege::Admin || self.euid == 0 }
}

// ── UserManager ───────────────────────────────────────────────────────────────

pub struct UserManager {
    users:    BTreeMap<UserId, User>,
    groups:   BTreeMap<GroupId, Group>,
    next_uid: UserId,
    next_gid: GroupId,
    /// Currently active session (logged-in user).
    pub session: Option<Session>,
    /// Failed login attempts (uid → count).
    failed_logins: BTreeMap<UserId, u32>,
    /// Temporary lockouts (uid → (until tick, consecutive lockouts)). Three
    /// failures lock an account for a while instead of for good: a permanent
    /// lock let anyone who can type `su root` (or reach a login prompt) lock
    /// root or any other user out of the system for good.
    lockouts: BTreeMap<UserId, (u64, u32)>,
}

/// Failures before an account is temporarily locked.
const MAX_LOGIN_FAILURES: u32 = 3;
/// First lockout length; doubles per consecutive lockout, up to 64x.
const LOCKOUT_BASE_SECS: u64 = 30;

impl UserManager {
    pub fn new() -> Self {
        let mut mgr = UserManager {
            users:        BTreeMap::new(),
            groups:       BTreeMap::new(),
            next_uid:     1000,
            next_gid:     1000,
            session:      None,
            failed_logins: BTreeMap::new(),
            lockouts:     BTreeMap::new(),
        };
        mgr.bootstrap();
        mgr
    }

    // ── Bootstrap default accounts ────────────────────────────────────────────

    fn bootstrap(&mut self) {
        // root group (gid 0)
        self.groups.insert(0, Group { gid: 0, name: String::from("root"), members: Vec::new() });
        // users group (gid 100)
        self.groups.insert(100, Group { gid: 100, name: String::from("users"), members: Vec::new() });
        // wheel group (gid 10) — members can sudo
        self.groups.insert(10, Group { gid: 10, name: String::from("wheel"), members: Vec::new() });

        // root account (uid 0). No password is set on a fresh system (empty
        // hash sentinel = "unset", no KDF at boot). The login screen lets root
        // in with an empty password on first boot; `passwd root` then sets a
        // real salted hash. Each account carries its own random salt for when
        // a password is set.
        self.users.insert(0, User {
            uid:           0,
            username:      String::from("root"),
            password_hash: String::new(),
            salt:          generate_salt(),
            privilege:     Privilege::Root,
            primary_gid:   0,
            home_dir:      String::from("/root"),
            shell:         String::from("/bin/sh"),
            locked:        false,
        });

        // Default unprivileged user. No hardcoded password is shipped: the
        // account is created LOCKED so it cannot be logged into until root sets
        // a password with `passwd user` and unlocks it with `unlock user`.
        self.users.insert(1000, User {
            uid:           1000,
            username:      String::from("user"),
            password_hash: String::new(),
            salt:          generate_salt(),
            privilege:     Privilege::User,
            primary_gid:   100,
            home_dir:      String::from("/Users/user"),
            shell:         String::from("/bin/sh"),
            locked:        true,
        });

        // Add default user to 'users' group
        if let Some(g) = self.groups.get_mut(&100) {
            g.members.push(1000);
        }

        // Boot-time root session: the kernel needs a working root identity for
        // privileged boot work (installing programs, starting services, reading
        // root-owned binaries) — without it the raw FS permission checks treat the
        // caller as "nobody" and deny access. This session is NOT authenticated:
        // the `AUTHENTICATED` gate stays false until a real interactive login
        // (console `login` or the GUI greeter) succeeds, so access is still gated
        // even though a root identity exists for kernel-context operations.
        self.session = Some(Session {
            uid:       0,
            euid:      0,
            username:  String::from("root"),
            privilege: Privilege::Root,
            cwd:       String::from("/"),
        });
    }

    // ── Session / Auth ────────────────────────────────────────────────────────

    pub fn current_session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    pub fn current_uid(&self) -> UserId {
        self.session.as_ref().map(|s| s.uid).unwrap_or(u32::MAX)
    }

    pub fn current_euid(&self) -> UserId {
        self.session.as_ref().map(|s| s.euid).unwrap_or(u32::MAX)
    }

    pub fn current_gid(&self) -> GroupId {
        let uid = self.current_uid();
        if uid == GUEST_UID {
            return GUEST_UID; // not in the table; never fall back to gid 0
        }
        self.users.get(&uid).map(|u| u.primary_gid).unwrap_or(0)
    }

    /// Open the temporary guest session (see `GUEST_UID`). It runs with the
    /// ordinary User role (apps need FS write/create to be usable at all; the
    /// Guest role's caps are read-only) but owns nothing outside its own
    /// throw-away home.
    pub fn login_guest(&mut self) -> UserId {
        self.session = Some(Session {
            uid: GUEST_UID,
            euid: GUEST_UID,
            username: String::from("guest"),
            privilege: Privilege::User,
            cwd: String::from(GUEST_HOME),
        });
        SESSION_UID.store(GUEST_UID, Ordering::SeqCst);
        SESSION_GID.store(GUEST_UID, Ordering::SeqCst);
        SESSION_PRIV.store(Privilege::User as u32, Ordering::SeqCst);
        AUTHENTICATED.store(true, Ordering::SeqCst);
        GUEST_UID
    }

    /// The authenticated session is the guest session.
    pub fn is_guest_session(&self) -> bool {
        is_authenticated() && self.session.as_ref().map_or(false, |s| s.uid == GUEST_UID)
    }

    pub fn is_root(&self) -> bool {
        self.session.as_ref().map(|s| s.euid == 0).unwrap_or(false)
    }

    /// Try to log in. Returns Ok(uid) or Err(reason).
    pub fn login(&mut self, username: &str, password: &str) -> Result<UserId, &'static str> {
        let uid = self.users.values()
            .find(|u| u.username == username)
            .map(|u| u.uid)
            .ok_or("user not found")?;

        if self.lockout_active(uid) {
            return Err("account temporarily locked: too many failed attempts");
        }

        let user = self.users.get(&uid).unwrap();
        if user.locked {
            return Err("account is locked");
        }
        // Never open a session on a blank password (a fresh install's root):
        // every login path (greeter, console, `su`/`login` builtins) must go
        // through `set_initial_password` first.
        if !user.has_password() {
            return Err("account has no password; create one first");
        }
        if !user.verify_password(password) {
            if self.note_login_failure(uid) {
                return Err("account temporarily locked: too many failed attempts");
            }
            return Err("incorrect password");
        }

        // Clear failure counter on success.
        self.clear_login_failures(uid);
        let user = self.users.get(&uid).unwrap();

        let priv_ = user.privilege;
        let home  = user.home_dir.clone();
        let uname = user.username.clone();
        let gid   = user.primary_gid;

        self.session = Some(Session {
            uid,
            euid: uid,
            username: uname,
            privilege: priv_,
            cwd: home,
        });
        // Publish the identity for the lock-free `authenticated_identity()` path,
        // then flip AUTHENTICATED last so a reader never sees a stale uid as live.
        SESSION_UID.store(uid, Ordering::SeqCst);
        SESSION_GID.store(gid, Ordering::SeqCst);
        SESSION_PRIV.store(priv_ as u32, Ordering::SeqCst);
        AUTHENTICATED.store(true, Ordering::SeqCst);
        Ok(uid)
    }

    /// Authenticate a console (serial TTY) login WITHOUT touching the GUI
    /// session: same lockout policy as [`login`](Self::login) (three failures
    /// lock the account), but accounts without a password are refused — a
    /// remote-ish console must never open on a blank password. Returns
    /// `(uid, primary gid, privilege, home)`.
    pub fn tty_authenticate(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<(UserId, GroupId, Privilege, String), &'static str> {
        let uid = self.users.values()
            .find(|u| u.username == username)
            .map(|u| u.uid)
            .ok_or("login incorrect")?;
        if self.lockout_active(uid) {
            return Err("account temporarily locked: too many failed attempts");
        }
        let user = self.users.get(&uid).unwrap();
        if user.locked {
            return Err("account is locked");
        }
        if !user.has_password() {
            return Err("account has no password; set one at the graphical login first");
        }
        if !user.verify_password(password) {
            if self.note_login_failure(uid) {
                return Err("account temporarily locked: too many failed attempts");
            }
            return Err("login incorrect");
        }
        let (gid, privilege, home) = (user.primary_gid, user.privilege, user.home_dir.clone());
        self.clear_login_failures(uid);
        Ok((uid, gid, privilege, home))
    }

    pub fn logout(&mut self) {
        self.session = None;
        AUTHENTICATED.store(false, Ordering::SeqCst);
        crate::kernel::clipboard::clear_all();
    }

    /// End the interactive (authenticated) session and return to the boot
    /// state: unauthenticated, with the kernel-context root identity restored
    /// (kernel-internal work keeps working; nothing is "logged in").
    pub fn end_session(&mut self) {
        AUTHENTICATED.store(false, Ordering::SeqCst);
        crate::kernel::clipboard::clear_all();
        self.session = Some(Session {
            uid: 0,
            euid: 0,
            username: String::from("root"),
            privilege: Privilege::Root,
            cwd: String::from("/"),
        });
    }

    /// Username of the authenticated session, if one is active.
    pub fn authenticated_username(&self) -> Option<String> {
        if !is_authenticated() {
            return None;
        }
        self.session.as_ref().map(|s| s.username.clone())
    }

    // ── User CRUD ─────────────────────────────────────────────────────────────

    pub fn add_user(
        &mut self,
        username: &str,
        password: &str,
        privilege: Privilege,
    ) -> Result<UserId, &'static str> {
        // Only root can create users.
        if !self.is_root() { return Err("permission denied"); }
        if self.users.values().any(|u| u.username == username) {
            return Err("username already exists");
        }
        let uid = self.next_uid;
        self.next_uid += 1;

        let gid = self.next_gid;
        self.next_gid += 1;
        self.groups.insert(gid, Group {
            gid,
            name: String::from(username),
            members: Vec::new(),
        });
        // Also add to 'users' group
        if let Some(g) = self.groups.get_mut(&100) {
            g.members.push(uid);
        }

        let salt = generate_salt();
        self.users.insert(uid, User {
            uid,
            username: String::from(username),
            password_hash: hash_password(password, &salt),
            salt,
            privilege,
            primary_gid: gid,
            home_dir: format!("/Users/{}", username),
            shell: String::from("/bin/sh"),
            locked: false,
        });

        Ok(uid)
    }

    pub fn del_user(&mut self, username: &str) -> Result<(), &'static str> {
        if !self.is_root() { return Err("permission denied"); }
        let uid = self.users.values()
            .find(|u| u.username == username)
            .map(|u| u.uid)
            .ok_or("user not found")?;
        if uid == 0 { return Err("cannot delete root"); }
        self.users.remove(&uid);
        // Remove from all groups
        for g in self.groups.values_mut() {
            g.members.retain(|&m| m != uid);
        }
        Ok(())
    }

    /// Create a login account on behalf of an already-authorised caller (the
    /// account syscall checks admin rights; unlike `add_user` this does not
    /// consult the global session). Validates the name (see
    /// [`rules::validate_username`]) and password, refuses names already used
    /// by an account or group, allocates a fresh uid/gid (never reusing a
    /// deleted one — see `serialize`), gives the user a personal group and
    /// membership of `users`, and stores only the salted PBKDF2 hash.
    /// Returns `(uid, gid, home)`. The caller persists (`save_to_disk`).
    pub fn create_account(
        &mut self,
        username: &str,
        password: &str,
        privilege: Privilege,
    ) -> Result<(UserId, GroupId, String), AccountError> {
        if rules::validate_username(username.as_bytes()).is_err() {
            return Err(AccountError::InvalidName);
        }
        if !rules::validate_password(password) {
            return Err(AccountError::InvalidPassword);
        }
        if !matches!(privilege, Privilege::User | Privilege::Admin) {
            return Err(AccountError::InvalidName);
        }
        if self.users.values().any(|u| u.username == username)
            || self.groups.values().any(|g| g.name == username)
        {
            return Err(AccountError::Exists);
        }
        if self.users.len() >= MAX_ACCOUNTS {
            return Err(AccountError::TableFull);
        }
        // Fresh ids: skip anything still present (a hand-edited shadow could
        // leave holes) and never wrap into the guest / system range.
        let mut uid = self.next_uid.max(1000);
        while self.users.contains_key(&uid) || uid == GUEST_UID {
            uid = uid.checked_add(1).ok_or(AccountError::TableFull)?;
        }
        let mut gid = self.next_gid.max(1000);
        while self.groups.contains_key(&gid) || gid == GUEST_UID {
            gid = gid.checked_add(1).ok_or(AccountError::TableFull)?;
        }
        if uid >= GUEST_UID || gid >= GUEST_UID {
            return Err(AccountError::TableFull);
        }
        self.next_uid = uid + 1;
        self.next_gid = gid + 1;

        self.groups.insert(gid, Group { gid, name: String::from(username), members: alloc::vec![uid] });
        if let Some(g) = self.groups.get_mut(&100) {
            if !g.members.contains(&uid) {
                g.members.push(uid);
            }
        }
        let salt = generate_salt();
        let home = format!("/Users/{}", username);
        self.users.insert(uid, User {
            uid,
            username: String::from(username),
            password_hash: hash_password(password, &salt),
            salt,
            privilege,
            primary_gid: gid,
            home_dir: home.clone(),
            shell: String::from("/bin/sh"),
            locked: false,
        });
        self.clear_login_failures(uid);
        Ok((uid, gid, home))
    }

    /// Delete an account on behalf of an already-authorised caller. Refuses
    /// root (and any Root-role account), and the account of the live
    /// authenticated session. Removes the user from every group and drops its
    /// personal group (same name, gid >= 1000) once empty. The home folder is
    /// left on disk. Returns the removed uid. The caller persists.
    pub fn delete_account(&mut self, username: &str) -> Result<UserId, AccountError> {
        let (uid, privilege) = self.users.values()
            .find(|u| u.username == username)
            .map(|u| (u.uid, u.privilege))
            .ok_or(AccountError::NotFound)?;
        if uid == 0 || privilege == Privilege::Root {
            return Err(AccountError::Protected);
        }
        if let Some((sess_uid, _, _)) = authenticated_identity() {
            if sess_uid == uid {
                return Err(AccountError::InUse);
            }
        }
        if self.session.as_ref().map_or(false, |s| s.uid == uid) {
            return Err(AccountError::InUse);
        }
        self.users.remove(&uid);
        self.clear_login_failures(uid);
        for g in self.groups.values_mut() {
            g.members.retain(|&m| m != uid);
        }
        let personal: Vec<GroupId> = self.groups.values()
            .filter(|g| g.gid >= 1000 && g.name == username && g.members.is_empty())
            .map(|g| g.gid)
            .collect();
        for gid in personal {
            if !self.users.values().any(|u| u.primary_gid == gid) {
                self.groups.remove(&gid);
            }
        }
        Ok(uid)
    }

    /// True if `username` exists and has never had a password set (the
    /// fresh-install state of root). Such an account can't log in until one is
    /// created via `set_initial_password`.
    pub fn needs_password_setup(&self, username: &str) -> bool {
        self.users.values().any(|u| u.username == username && !u.locked && u.password_hash.is_empty())
    }

    /// Set the FIRST password of an account that has none. Only valid in that
    /// state, so the login agent can't use it to overwrite a real password.
    pub fn set_initial_password(&mut self, username: &str, password: &str) -> Result<(), &'static str> {
        if password.chars().count() < MIN_PASSWORD_LEN {
            return Err("password too short");
        }
        let target = self.users.values_mut()
            .find(|u| u.username == username)
            .ok_or("user not found")?;
        if target.locked || !target.password_hash.is_empty() {
            return Err("account already has a password");
        }
        let salt = generate_salt();
        target.password_hash = hash_password(password, &salt);
        target.salt = salt;
        Ok(())
    }

    pub fn passwd(&mut self, username: &str, new_password: &str) -> Result<(), &'static str> {
        // Root can change anyone; others can only change their own.
        let caller_uid = self.current_uid();
        let target = self.users.values_mut()
            .find(|u| u.username == username)
            .ok_or("user not found")?;

        if caller_uid != 0 && caller_uid != target.uid {
            return Err("permission denied");
        }
        // Once a password is being set, it must be non-empty (no blank logins).
        if new_password.is_empty() {
            return Err("password cannot be empty");
        }
        let salt = generate_salt();
        target.password_hash = hash_password(new_password, &salt);
        target.salt = salt;
        Ok(())
    }

    pub fn lock_user(&mut self, username: &str) -> Result<(), &'static str> {
        if !self.is_root() { return Err("permission denied"); }
        let u = self.users.values_mut().find(|u| u.username == username).ok_or("not found")?;
        u.locked = true;
        Ok(())
    }

    pub fn unlock_user(&mut self, username: &str) -> Result<(), &'static str> {
        if !self.is_root() { return Err("permission denied"); }
        let u = self.users.values_mut().find(|u| u.username == username).ok_or("not found")?;
        u.locked = false;
        let uid = u.uid;
        self.clear_login_failures(uid);
        Ok(())
    }

    pub fn set_privilege(&mut self, username: &str, priv_: Privilege) -> Result<(), &'static str> {
        if !self.is_root() { return Err("permission denied"); }
        let u = self.users.values_mut().find(|u| u.username == username).ok_or("not found")?;
        u.privilege = priv_;
        Ok(())
    }

    // ── Group management ──────────────────────────────────────────────────────

    pub fn add_group(&mut self, name: &str) -> Result<GroupId, &'static str> {
        if !self.is_root() { return Err("permission denied"); }
        if self.groups.values().any(|g| g.name == name) {
            return Err("group already exists");
        }
        let gid = self.next_gid;
        self.next_gid += 1;
        self.groups.insert(gid, Group { gid, name: String::from(name), members: Vec::new() });
        Ok(gid)
    }

    pub fn usermod_add_group(&mut self, username: &str, group_name: &str) -> Result<(), &'static str> {
        if !self.is_root() { return Err("permission denied"); }
        let uid = self.users.values().find(|u| u.username == username).map(|u| u.uid).ok_or("user not found")?;
        let grp = self.groups.values_mut().find(|g| g.name == group_name).ok_or("group not found")?;
        if !grp.members.contains(&uid) { grp.members.push(uid); }
        Ok(())
    }

    // ── Queries ───────────────────────────────────────────────────────────────

    pub fn list_users(&self) -> Vec<&User> {
        self.users.values().collect()
    }

    pub fn list_groups(&self) -> Vec<&Group> {
        self.groups.values().collect()
    }

    pub fn get_user_by_name(&self, name: &str) -> Option<&User> {
        self.users.values().find(|u| u.username == name)
    }

    /// Return the current number of recorded failed login attempts for a uid.
    /// Is `uid` inside a temporary lockout? An expired one is cleared here
    /// (its failure count with it); the consecutive-lockout count is kept so
    /// repeated guessing waits longer each time.
    fn lockout_active(&mut self, uid: UserId) -> bool {
        let now = crate::kernel::interrupts::get_ticks();
        match self.lockouts.get(&uid) {
            Some(&(until, _)) if now < until => true,
            Some(&(until, _)) if until != 0 => {
                if let Some(l) = self.lockouts.get_mut(&uid) {
                    l.0 = 0;
                }
                self.failed_logins.remove(&uid);
                false
            }
            _ => false,
        }
    }

    /// Count a failed attempt; returns true if it started a lockout.
    fn note_login_failure(&mut self, uid: UserId) -> bool {
        let c = self.failed_logins.entry(uid).or_insert(0);
        *c += 1;
        if *c < MAX_LOGIN_FAILURES {
            return false;
        }
        let strikes = self.lockouts.get(&uid).map_or(0, |l| l.1);
        let secs = LOCKOUT_BASE_SECS << strikes.min(6);
        let until = crate::kernel::interrupts::get_ticks()
            .saturating_add(secs * crate::kernel::interrupts::TIMER_FREQ_HZ);
        self.lockouts.insert(uid, (until, strikes.saturating_add(1)));
        true
    }

    fn clear_login_failures(&mut self, uid: UserId) {
        self.failed_logins.remove(&uid);
        self.lockouts.remove(&uid);
    }

    pub fn failed_logins_for(&self, uid: UserId) -> u32 {
        self.failed_logins.get(&uid).copied().unwrap_or(0)
    }

    pub fn get_user_by_uid(&self, uid: UserId) -> Option<&User> {
        self.users.get(&uid)
    }

    /// Groups the given uid belongs to.
    pub fn groups_for_uid(&self, uid: UserId) -> Vec<&Group> {
        self.groups.values().filter(|g| g.members.contains(&uid)).collect()
    }

    // ── Permission helpers ────────────────────────────────────────────────────

    /// Check if the current session can execute a file.
    /// Uses the FilePerm stored in the VFS node metadata (if available);
    /// falls back to world-executable if permissions are not tracked.
    pub fn can_execute_file(&self, owner_uid: UserId, owner_gid: GroupId, perm: FilePerm) -> bool {
        let sess = match &self.session {
            Some(s) => s,
            None    => return false,
        };
        let gid = self.users.get(&sess.uid)
            .map(|u| u.primary_gid)
            .unwrap_or(0);
        perm.check(sess.euid, gid, owner_uid, owner_gid, false, false, true)
    }

    pub fn can_read_file(&self, owner_uid: UserId, owner_gid: GroupId, perm: FilePerm) -> bool {
        let sess = match &self.session { Some(s) => s, None => return false };
        let gid  = self.users.get(&sess.uid).map(|u| u.primary_gid).unwrap_or(0);
        perm.check(sess.euid, gid, owner_uid, owner_gid, true, false, false)
    }

    pub fn can_write_file(&self, owner_uid: UserId, owner_gid: GroupId, perm: FilePerm) -> bool {
        let sess = match &self.session { Some(s) => s, None => return false };
        let gid  = self.users.get(&sess.uid).map(|u| u.primary_gid).unwrap_or(0);
        perm.check(sess.euid, gid, owner_uid, owner_gid, false, true, false)
    }

    // ── Sudo support ─────────────────────────────────────────────────────────

    /// Returns true if the current session user is allowed to use sudo.
    /// Root always can; members of the `wheel` group (gid 10) can;
    /// admin/root privilege level can.
    pub fn can_sudo(&self) -> bool {
        let uid = self.current_uid();
        if uid == 0 { return true; }
        // wheel group
        if let Some(wheel) = self.groups.get(&10) {
            if wheel.members.contains(&uid) { return true; }
        }
        self.session.as_ref()
            .map(|s| s.privilege >= Privilege::Admin)
            .unwrap_or(false)
    }

    /// Verify the current user's own password (for sudo prompt).
    pub fn verify_own_password(&self, password: &str) -> bool {
        let uid = self.current_uid();
        self.users.get(&uid)
            .map(|u| u.verify_password(password))
            .unwrap_or(false)
    }

    /// Elevate the effective uid to 0 (called after sudo password success).
    pub fn begin_sudo(&mut self) {
        if let Some(s) = self.session.as_mut() {
            s.euid = 0;
        }
    }

    /// Drop the sudo elevation — restore euid to the real uid.
    pub fn end_sudo(&mut self) {
        if let Some(s) = self.session.as_mut() {
            if s.uid != 0 {
                s.euid = s.uid;
            }
        }
    }

    /// Convenience: verify own password AND elevate if successful.
    pub fn authenticate_sudo(&mut self, password: &str) -> Result<(), &'static str> {
        if !self.can_sudo() {
            return Err("not in sudoers");
        }
        let uid = self.current_uid();
        // check failed-login lockout
        if self.lockout_active(uid) {
            return Err("too many failed attempts");
        }
        if !self.verify_own_password(password) {
            if self.note_login_failure(uid) {
                return Err("too many failed attempts");
            }
            return Err("incorrect password");
        }
        self.clear_login_failures(uid);
        self.begin_sudo();
        Ok(())
    }

    // ── Persistence (serialize to / from `/etc/shadow`) ───────────────────────

    /// Serialize the user + group database to the on-disk text format. One record
    /// per line: `u:username:uid:gid:priv:locked:salthex:hash:home:shell` for users,
    /// `g:gid:name:member,member` for groups. Session state is intentionally not
    /// persisted (login happens fresh each boot).
    pub fn serialize(&self) -> String {
        let mut out = String::from("# MikroOS shadow v1\n");
        for u in self.users.values() {
            out.push_str(&format!(
                "u:{}:{}:{}:{}:{}:{}:{}:{}:{}\n",
                u.username, u.uid, u.primary_gid, u.privilege.as_str(),
                if u.locked { 1 } else { 0 },
                hex_encode(&u.salt), u.password_hash, u.home_dir, u.shell,
            ));
        }
        for g in self.groups.values() {
            let members: Vec<String> = g.members.iter().map(|m| format!("{}", m)).collect();
            out.push_str(&format!("g:{}:{}:{}\n", g.gid, g.name, members.join(",")));
        }
        // High-water marks, so a deleted account's uid/gid is never handed to
        // a new account after a reboot (it could still own files). Older
        // kernels ignore unknown record kinds.
        out.push_str(&format!("n:{}:{}\n", self.next_uid, self.next_gid));
        out
    }

    /// Replace the in-memory database from serialized text. Returns the number of
    /// users parsed; on a parse that yields no root user the caller should keep the
    /// bootstrap defaults rather than wiping the system out.
    pub fn load_serialized(&mut self, data: &str) -> usize {
        let mut users: BTreeMap<UserId, User> = BTreeMap::new();
        let mut groups: BTreeMap<GroupId, Group> = BTreeMap::new();
        let mut next_ids: Option<(UserId, GroupId)> = None;

        for line in data.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') { continue; }
            let f: Vec<&str> = line.split(':').collect();
            match f.first() {
                Some(&"u") if f.len() == 10 => {
                    let (uid, gid) = match (f[2].parse(), f[3].parse()) {
                        (Ok(a), Ok(b)) => (a, b),
                        _ => continue,
                    };
                    let salt = match hex_decode_16(f[6]) { Some(s) => s, None => continue };
                    users.insert(uid, User {
                        uid,
                        username:      String::from(f[1]),
                        primary_gid:   gid,
                        privilege:     Privilege::from_str(f[4]).unwrap_or(Privilege::User),
                        locked:        f[5] == "1",
                        salt,
                        password_hash: String::from(f[7]),
                        home_dir:      String::from(f[8]),
                        shell:         String::from(f[9]),
                    });
                }
                Some(&"n") if f.len() == 3 => {
                    if let (Ok(u), Ok(g)) = (f[1].parse::<UserId>(), f[2].parse::<GroupId>()) {
                        if u < GUEST_UID && g < GUEST_UID {
                            next_ids = Some((u, g));
                        }
                    }
                }
                Some(&"g") if f.len() == 4 => {
                    let gid: GroupId = match f[1].parse() { Ok(g) => g, Err(_) => continue };
                    let members = f[3].split(',').filter_map(|m| m.parse().ok()).collect();
                    groups.insert(gid, Group { gid, name: String::from(f[2]), members });
                }
                _ => {}
            }
        }

        if !users.contains_key(&0) {
            return 0; // no root → refuse to replace defaults
        }

        self.next_uid = users.keys().filter(|&&u| u >= 1000).max().map(|m| m + 1).unwrap_or(1000);
        self.next_gid = groups.keys().filter(|&&g| g >= 1000).max().map(|m| m + 1).unwrap_or(1000);
        if let Some((u, g)) = next_ids {
            self.next_uid = self.next_uid.max(u);
            self.next_gid = self.next_gid.max(g);
        }
        self.users = users;
        self.groups = groups;
        self.users.len()
    }
}

// ── Account management errors ─────────────────────────────────────────────────

/// Upper bound on the number of accounts (matches the 64-record listing cap).
pub const MAX_ACCOUNTS: usize = 64;

/// Why `create_account` / `delete_account` failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountError {
    InvalidName,
    InvalidPassword,
    Exists,
    NotFound,
    /// root / a Root-role account.
    Protected,
    /// The account of the live session.
    InUse,
    TableFull,
}

// ── Hex helpers (salt encode/decode) ──────────────────────────────────────────

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes { s.push_str(&format!("{:02x}", b)); }
    s
}

fn hex_decode_16(s: &str) -> Option<[u8; SALT_LEN]> {
    if s.len() != SALT_LEN * 2 { return None; }
    let mut out = [0u8; SALT_LEN];
    for i in 0..SALT_LEN {
        out[i] = u8::from_str_radix(&s[i*2..i*2+2], 16).ok()?;
    }
    Some(out)
}

// ── Global singleton ──────────────────────────────────────────────────────────

lazy_static! {
    pub static ref USER_MANAGER: Mutex<UserManager> = Mutex::new(UserManager::new());
}

pub fn init() {
    // Force lazy init and log first session
    let mgr = USER_MANAGER.lock();
    if let Some(s) = mgr.current_session() {
        crate::serial_println!("[users] Auto-session: uid={} ({})", s.uid, s.username);
    }
}

/// Minimum length for a newly created password (first-boot setup).
pub const MIN_PASSWORD_LEN: usize = 6;

const SHADOW_PATH: &str = "/etc/shadow";
const SHADOW_DISK: &str = "etc/shadow"; // mikrofs name (no leading slash)

/// Persist the user/group database to `/etc/shadow` (VFS) and mirror it to the
/// on-disk MikroFS so it survives reboot. Lock discipline: the `USER_MANAGER` lock
/// is dropped before any FILESYSTEM/mikrofs access (those layers consult
/// `USER_MANAGER` for permission checks, so holding it across them could deadlock).
pub fn save_to_disk() {
    let data = USER_MANAGER.lock().serialize();

    {
        let mut fs = crate::servers::filesystem::FILESYSTEM.lock();
        let _ = fs.create_dir_all("/etc");
        if fs.write_file(SHADOW_PATH, data.as_bytes()).is_ok() {
            let _ = fs.set_mode(SHADOW_PATH, 0o600);
            let _ = fs.set_owner(SHADOW_PATH, 0, 0);
        }
    }

    // Mirror to MikroFS so mount_hard_drive() rehydrates it next boot.
    use crate::servers::mikrofs;
    if !mikrofs::exists("etc") {
        let _ = mikrofs::create_dir("etc");
    }
    if !mikrofs::exists(SHADOW_DISK) {
        let _ = mikrofs::create_file(SHADOW_DISK);
    }
    if mikrofs::write_file(SHADOW_DISK, data.as_bytes()).is_ok() {
        let attrs = mikrofs::FileAttributes {
            hidden: false, locked: false,
            read: true, write: true, execute: false,
            tags: alloc::vec::Vec::new(),
            owner: Some(mikrofs::FileOwner { mode: 0o600, uid: 0, gid: 0 }),
        };
        let _ = mikrofs::set_attributes(SHADOW_DISK, &attrs);
    }
}

/// Load the user/group database from `/etc/shadow` at boot. The file is already
/// hydrated into the VFS by `mount_hard_drive()`, so we read it from there. If it
/// is absent (first boot) or unparseable, the bootstrap defaults are kept and a
/// fresh `/etc/shadow` is written so subsequent boots persist.
pub fn load_from_disk() {
    let content = {
        let mut fs = crate::servers::filesystem::FILESYSTEM.lock();
        // MikroFS persists only coarse r/w/x booleans (no owner, no per-class
        // bits), so rehydration turns /etc/shadow into 0666 — readable (offline
        // hash cracking) and writable (blank root's hash) by everyone. Re-assert
        // the real policy on every boot, before anything else can open it.
        if fs.exists(SHADOW_PATH) {
            let _ = fs.set_mode(SHADOW_PATH, 0o600);
            let _ = fs.set_owner(SHADOW_PATH, 0, 0);
        }
        fs.read_file(SHADOW_PATH).map(|b| b.to_vec()).ok()
    };

    match content {
        Some(bytes) => {
            let text = alloc::string::String::from_utf8_lossy(&bytes);
            let n = USER_MANAGER.lock().load_serialized(&text);
            if n > 0 {
                crate::serial_println!("[users] loaded {} accounts from {}", n, SHADOW_PATH);
            } else {
                crate::serial_println!("[users] {} unparseable; keeping defaults", SHADOW_PATH);
                save_to_disk();
            }
        }
        None => {
            crate::serial_println!("[users] no {}; creating from defaults", SHADOW_PATH);
            save_to_disk();
        }
    }
}

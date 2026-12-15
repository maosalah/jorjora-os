//! خادم الأمان - Security Server
//! 
//! خدمة الأمان والتحكم في الوصول
//! Security and access control service

use alloc::string::String;
use alloc::vec::Vec;
use alloc::collections::BTreeMap;

use super::{Service, ServiceState, ServiceInfo, ServiceError};
use crate::kernel::ipc::Message;
use crate::kernel::scheduler::ProcessId;

/// مستوى الصلاحيات
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PrivilegeLevel {
    /// ضيف
    Guest = 0,
    /// مستخدم
    User = 1,
    /// مدير
    Admin = 2,
    /// نظام
    System = 3,
    /// نواة
    Kernel = 4,
}

/// معرف المستخدم
pub type UserId = u32;

/// معلومات المستخدم
#[derive(Debug, Clone)]
pub struct UserInfo {
    pub uid: UserId,
    pub username: String,
    pub privilege: PrivilegeLevel,
    pub home_dir: String,
}

/// نوع القدرة
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// قراءة الملفات
    FileRead,
    /// كتابة الملفات
    FileWrite,
    /// تنفيذ البرامج
    Execute,
    /// الوصول للشبكة
    Network,
    /// الوصول للأجهزة
    Hardware,
    /// إدارة العمليات
    ProcessManage,
    /// إدارة المستخدمين
    UserManage,
    /// إدارة النظام
    SystemManage,
}

/// خادم الأمان
pub struct SecurityServer {
    state: ServiceState,
    users: BTreeMap<UserId, UserInfo>,
    process_capabilities: BTreeMap<ProcessId, Vec<Capability>>,
    next_uid: UserId,
}

impl SecurityServer {
    pub fn new() -> Self {
        let mut server = SecurityServer {
            state: ServiceState::Stopped,
            users: BTreeMap::new(),
            process_capabilities: BTreeMap::new(),
            next_uid: 1000,
        };
        
        // إنشاء مستخدم النظام
        server.users.insert(0, UserInfo {
            uid: 0,
            username: String::from("root"),
            privilege: PrivilegeLevel::Kernel,
            home_dir: String::from("/"),
        });
        
        // إنشاء مستخدم افتراضي
        server.users.insert(1000, UserInfo {
            uid: 1000,
            username: String::from("user"),
            privilege: PrivilegeLevel::User,
            home_dir: String::from("/Users/user"),
        });
        
        server
    }

    /// إنشاء مستخدم
    pub fn create_user(&mut self, username: &str, privilege: PrivilegeLevel) -> UserId {
        let uid = self.next_uid;
        self.next_uid += 1;
        
        self.users.insert(uid, UserInfo {
            uid,
            username: String::from(username),
            privilege,
            home_dir: alloc::format!("/Users/{}", username),
        });
        
        uid
    }

    /// الحصول على معلومات مستخدم
    pub fn get_user(&self, uid: UserId) -> Option<&UserInfo> {
        self.users.get(&uid)
    }

    /// منح قدرة لعملية
    pub fn grant_capability(&mut self, pid: ProcessId, cap: Capability) {
        self.process_capabilities
            .entry(pid)
            .or_insert_with(Vec::new)
            .push(cap);
    }

    /// التحقق من قدرة عملية
    pub fn check_capability(&self, pid: ProcessId, cap: Capability) -> bool {
        self.process_capabilities
            .get(&pid)
            .map(|caps| caps.contains(&cap))
            .unwrap_or(false)
    }

    /// سحب قدرة من عملية
    pub fn revoke_capability(&mut self, pid: ProcessId, cap: Capability) {
        if let Some(caps) = self.process_capabilities.get_mut(&pid) {
            caps.retain(|c| *c != cap);
        }
    }

    /// قائمة المستخدمين
    pub fn list_users(&self) -> Vec<&UserInfo> {
        self.users.values().collect()
    }
}

impl Service for SecurityServer {
    fn start(&mut self) -> Result<(), ServiceError> {
        self.state = ServiceState::Running;
        Ok(())
    }

    fn stop(&mut self) -> Result<(), ServiceError> {
        self.state = ServiceState::Stopped;
        Ok(())
    }

    fn state(&self) -> ServiceState {
        self.state
    }

    fn handle_message(&mut self, _msg: Message) -> Result<Message, ServiceError> {
        Err(ServiceError::Internal(String::from("Not implemented")))
    }

    fn info(&self) -> ServiceInfo {
        ServiceInfo {
            id: 3,
            name: String::from("security"),
            name_ar: String::from("amn"),
            state: self.state,
            pid: None,
            description: String::from("Security Service"),
        }
    }
}

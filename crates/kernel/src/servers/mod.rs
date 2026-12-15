//! System Servers - MikroOS
//! 
//! User-space servers following microkernel architecture

pub mod filesystem;
pub mod mikrofs;
pub mod network;
pub mod security;
pub mod package;
pub mod journal;
pub mod mount;
pub mod fat;
pub mod filelock;
pub mod quota;
pub mod encrypt;

use crate::kernel::scheduler::ProcessId;
use crate::kernel::ipc::Message;
use alloc::string::String;
use alloc::vec::Vec;

/// معرف الخدمة
pub type ServiceId = u32;

/// حالة الخدمة
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    /// متوقفة
    Stopped,
    /// بدء التشغيل
    Starting,
    /// تعمل
    Running,
    /// متوقفة مؤقتاً
    Paused,
    /// خطأ
    Error,
}

/// معلومات الخدمة
#[derive(Debug, Clone)]
pub struct ServiceInfo {
    /// معرف الخدمة
    pub id: ServiceId,
    /// اسم الخدمة
    pub name: String,
    /// اسم الخدمة بالعربية
    pub name_ar: String,
    /// الحالة
    pub state: ServiceState,
    /// معرف العملية
    pub pid: Option<ProcessId>,
    /// وصف الخدمة
    pub description: String,
}

/// واجهة الخدمة
pub trait Service {
    /// بدء الخدمة
    fn start(&mut self) -> Result<(), ServiceError>;
    
    /// إيقاف الخدمة
    fn stop(&mut self) -> Result<(), ServiceError>;
    
    /// الحصول على الحالة
    fn state(&self) -> ServiceState;
    
    /// معالجة رسالة
    fn handle_message(&mut self, msg: Message) -> Result<Message, ServiceError>;
    
    /// الحصول على معلومات الخدمة
    fn info(&self) -> ServiceInfo;
}

/// أخطاء الخدمة
#[derive(Debug, Clone)]
pub enum ServiceError {
    /// الخدمة غير موجودة
    NotFound,
    /// الخدمة متوقفة
    NotRunning,
    /// الخدمة تعمل بالفعل
    AlreadyRunning,
    /// فشل في البدء
    StartFailed(String),
    /// فشل في الإيقاف
    StopFailed(String),
    /// خطأ IPC
    IpcError(String),
    /// غير مصرح
    Unauthorized,
    /// خطأ داخلي
    Internal(String),
}

/// مدير الخدمات
pub struct ServiceManager {
    services: Vec<ServiceInfo>,
    next_id: ServiceId,
}

impl ServiceManager {
    /// إنشاء مدير جديد
    pub const fn new() -> Self {
        ServiceManager {
            services: Vec::new(),
            next_id: 1,
        }
    }

    /// تسجيل خدمة
    pub fn register(&mut self, name: &str, name_ar: &str, description: &str) -> ServiceId {
        let id = self.next_id;
        self.next_id += 1;
        
        self.services.push(ServiceInfo {
            id,
            name: String::from(name),
            name_ar: String::from(name_ar),
            state: ServiceState::Stopped,
            pid: None,
            description: String::from(description),
        });
        
        id
    }

    /// الحصول على قائمة الخدمات
    pub fn list(&self) -> &[ServiceInfo] {
        &self.services
    }

    /// الحصول على خدمة
    pub fn get(&self, id: ServiceId) -> Option<&ServiceInfo> {
        self.services.iter().find(|s| s.id == id)
    }

    /// تحديث حالة خدمة
    pub fn update_state(&mut self, id: ServiceId, state: ServiceState) {
        if let Some(service) = self.services.iter_mut().find(|s| s.id == id) {
            service.state = state;
        }
    }
}

/// تهيئة خوادم النظام
pub fn init() -> ServiceManager {
    let mut manager = ServiceManager::new();
    
    // تسجيل الخدمات الأساسية
    manager.register(
        "filesystem", 
        "nizam_al_milaffat", 
        "File system service / Khidmat nizam al-milaffat"
    );
    
    manager.register(
        "network", 
        "shabaka", 
        "Network service / Khidmat al-shabaka"
    );
    
    manager.register(
        "security", 
        "amn", 
        "Security service / Khidmat al-amn"
    );
    
    manager.register(
        "package", 
        "huzam", 
        "Package manager / Mudir al-huzam"
    );
    
    manager
}

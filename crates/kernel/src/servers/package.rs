//! مدير الحزم - Package Manager
//! 
//! خدمة إدارة حزم البرمجيات
//! Software package management service

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use alloc::collections::BTreeMap;

use super::{Service, ServiceState, ServiceInfo, ServiceError};
use crate::kernel::ipc::Message;

/// حالة الحزمة
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageState {
    /// متاحة
    Available,
    /// مثبتة
    Installed,
    /// تحديث متاح
    UpdateAvailable,
    /// قيد التثبيت
    Installing,
}

/// معلومات الحزمة
#[derive(Debug, Clone)]
pub struct PackageInfo {
    /// اسم الحزمة
    pub name: String,
    /// الاسم بالعربية
    pub name_ar: String,
    /// الإصدار
    pub version: String,
    /// الوصف
    pub description: String,
    /// الحالة
    pub state: PackageState,
    /// الحجم بالكيلوبايت
    pub size_kb: u64,
    /// التبعيات
    pub dependencies: Vec<String>,
}

/// مدير الحزم
pub struct PackageManager {
    state: ServiceState,
    packages: BTreeMap<String, PackageInfo>,
    installed: Vec<String>,
}

impl PackageManager {
    pub fn new() -> Self {
        let mut pm = PackageManager {
            state: ServiceState::Stopped,
            packages: BTreeMap::new(),
            installed: Vec::new(),
        };
        
        // حزم افتراضية
        pm.register_package(PackageInfo {
            name: String::from("mikro-core"),
            name_ar: String::from("نواة-مايكرو"),
            version: String::from("0.1.0"),
            description: String::from("MikroOS core system / Nizam MikroOS al-asasi"),
            state: PackageState::Installed,
            size_kb: 512,
            dependencies: Vec::new(),
        });
        
        pm.register_package(PackageInfo {
            name: String::from("arabic-fonts"),
            name_ar: String::from("خطوط-عربية"),
            version: String::from("1.0.0"),
            description: String::from("Arabic font collection / Majmu'at al-khutut al-'Arabiyya"),
            state: PackageState::Available,
            size_kb: 2048,
            dependencies: Vec::new(),
        });
        
        pm.register_package(PackageInfo {
            name: String::from("text-editor"),
            name_ar: String::from("محرر-نصوص"),
            version: String::from("0.5.0"),
            description: String::from("Simple text editor / Muharrir nusus basit"),
            state: PackageState::Available,
            size_kb: 128,
            dependencies: vec![String::from("mikro-core")],
        });
        
        pm.installed.push(String::from("mikro-core"));
        
        pm
    }

    /// تسجيل حزمة
    pub fn register_package(&mut self, pkg: PackageInfo) {
        self.packages.insert(pkg.name.clone(), pkg);
    }

    /// تثبيت حزمة
    pub fn install(&mut self, name: &str) -> Result<(), PkgError> {
        let pkg = self.packages.get_mut(name).ok_or(PkgError::NotFound)?;
        
        if pkg.state == PackageState::Installed {
            return Err(PkgError::AlreadyInstalled);
        }
        
        // التحقق من التبعيات
        for dep in &pkg.dependencies {
            if !self.installed.contains(dep) {
                return Err(PkgError::MissingDependency(dep.clone()));
            }
        }
        
        pkg.state = PackageState::Installed;
        self.installed.push(name.to_string());
        
        Ok(())
    }

    /// إزالة حزمة
    pub fn remove(&mut self, name: &str) -> Result<(), PkgError> {
        {
            let pkg = self.packages.get(name).ok_or(PkgError::NotFound)?;
            if pkg.state != PackageState::Installed {
                return Err(PkgError::NotInstalled);
            }
        }
        
        // التحقق من عدم وجود حزم تعتمد عليها
        let name_string = name.to_string();
        for (_, other) in &self.packages {
            if other.state == PackageState::Installed && other.dependencies.contains(&name_string) {
                return Err(PkgError::RequiredByOther);
            }
        }
        
        if let Some(pkg) = self.packages.get_mut(name) {
            pkg.state = PackageState::Available;
        }
        self.installed.retain(|n| n != name);
        
        Ok(())
    }

    /// قائمة الحزم
    pub fn list(&self) -> Vec<&PackageInfo> {
        self.packages.values().collect()
    }

    /// قائمة المثبتة
    pub fn list_installed(&self) -> Vec<&PackageInfo> {
        self.packages
            .values()
            .filter(|p| p.state == PackageState::Installed)
            .collect()
    }

    /// البحث
    pub fn search(&self, query: &str) -> Vec<&PackageInfo> {
        let query_lower = query.to_lowercase();
        self.packages
            .values()
            .filter(|p| {
                p.name.to_lowercase().contains(&query_lower) ||
                p.description.to_lowercase().contains(&query_lower)
            })
            .collect()
    }
}

/// أخطاء الحزم
#[derive(Debug, Clone)]
pub enum PkgError {
    NotFound,
    AlreadyInstalled,
    NotInstalled,
    MissingDependency(String),
    RequiredByOther,
    DownloadFailed,
}

impl Service for PackageManager {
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
            id: 4,
            name: String::from("package"),
            name_ar: String::from("huzam"),
            state: self.state,
            pid: None,
            description: String::from("Package Manager Service"),
        }
    }
}

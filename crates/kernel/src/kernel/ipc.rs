//! الاتصال بين العمليات - Inter-Process Communication (IPC)
//! 
//! نظام رسائل بسيط للاتصال بين العمليات
//! Simple message-passing system for inter-process communication

use alloc::collections::BTreeMap;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;
use lazy_static::lazy_static;
use super::scheduler::ProcessId;

/// حجم الرسالة الأقصى
pub const MAX_MESSAGE_SIZE: usize = 4096;

/// Maximum messages buffered per receiver mailbox before sends are rejected,
/// bounding kernel memory against a flooding sender (DoS protection).
pub const MAX_MAILBOX_MESSAGES: usize = 64;

/// أنواع الرسائل
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    /// طلب
    Request,
    /// استجابة
    Response,
    /// إشعار
    Notification,
    /// إشارة
    Signal,
}

/// هيكل الرسالة
#[derive(Debug, Clone)]
pub struct Message {
    /// معرف المرسل
    pub sender: ProcessId,
    /// معرف المستقبل
    pub receiver: ProcessId,
    /// نوع الرسالة
    pub msg_type: MessageType,
    /// البيانات
    pub data: Vec<u8>,
    /// معرف الرسالة
    pub id: u64,
}

impl Message {
    /// إنشاء رسالة جديدة
    pub fn new(sender: ProcessId, receiver: ProcessId, msg_type: MessageType, data: Vec<u8>) -> Self {
        // Atomic, race-free message id (was a non-synchronized `static mut`).
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

        Message {
            sender,
            receiver,
            msg_type,
            data,
            id,
        }
    }
}

/// قناة الاتصال
#[derive(Debug)]
pub struct Channel {
    /// معرف القناة
    pub id: u64,
    /// صندوق الرسائل
    inbox: VecDeque<Message>,
    /// العمليات المتصلة
    connected: Vec<ProcessId>,
}

impl Channel {
    /// إنشاء قناة جديدة
    pub fn new(id: u64) -> Self {
        Channel {
            id,
            inbox: VecDeque::new(),
            connected: Vec::new(),
        }
    }

    /// إرسال رسالة
    pub fn send(&mut self, msg: Message) -> Result<(), IpcError> {
        if msg.data.len() > MAX_MESSAGE_SIZE {
            return Err(IpcError::MessageTooLarge);
        }
        self.inbox.push_back(msg);
        Ok(())
    }

    /// استقبال رسالة
    pub fn receive(&mut self) -> Option<Message> {
        self.inbox.pop_front()
    }

    /// التحقق من وجود رسائل
    pub fn has_messages(&self) -> bool {
        !self.inbox.is_empty()
    }

    /// عدد الرسائل المنتظرة
    pub fn pending_count(&self) -> usize {
        self.inbox.len()
    }

    /// ربط عملية بالقناة
    pub fn connect(&mut self, pid: ProcessId) {
        if !self.connected.contains(&pid) {
            self.connected.push(pid);
        }
    }

    /// فصل عملية من القناة
    pub fn disconnect(&mut self, pid: ProcessId) {
        self.connected.retain(|&p| p != pid);
    }
}

/// أخطاء IPC
#[derive(Debug, Clone, Copy)]
pub enum IpcError {
    /// القناة غير موجودة
    ChannelNotFound,
    /// الرسالة كبيرة جداً
    MessageTooLarge,
    /// لا توجد رسائل
    NoMessages,
    /// المستقبل غير موجود
    ReceiverNotFound,
    /// تم رفض الاتصال
    ConnectionRefused,
    /// The receiver's mailbox is full (back-pressure / DoS guard).
    QueueFull,
}

/// مدير IPC
pub struct IpcManager {
    /// القنوات
    channels: Vec<Channel>,
    /// عداد القنوات
    next_channel_id: u64,
    /// Per-process mailboxes, keyed by pid. R4: a BTreeMap gives O(log n) send/recv
    /// lookup (was an O(n) linear scan of a Vec) — the IPC lock is held for less time
    /// on the hot GUI message path, so it serializes less under SMP.
    mailboxes: BTreeMap<ProcessId, VecDeque<Message>>,
}

impl IpcManager {
    /// إنشاء مدير جديد
    pub const fn new() -> Self {
        IpcManager {
            channels: Vec::new(),
            next_channel_id: 1,
            mailboxes: BTreeMap::new(),
        }
    }

    /// إنشاء قناة جديدة
    pub fn create_channel(&mut self) -> u64 {
        let id = self.next_channel_id;
        self.next_channel_id += 1;
        self.channels.push(Channel::new(id));
        id
    }

    /// إرسال رسالة مباشرة
    pub fn send_direct(&mut self, msg: Message) -> Result<(), IpcError> {
        let receiver = msg.receiver;
        
        if msg.data.len() > MAX_MESSAGE_SIZE {
            return Err(IpcError::MessageTooLarge);
        }

        // O(log n) lookup of the receiver's mailbox (creating it if absent).
        let mailbox = self.mailboxes.entry(receiver).or_insert_with(VecDeque::new);
        if mailbox.len() >= MAX_MAILBOX_MESSAGES {
            return Err(IpcError::QueueFull);
        }
        mailbox.push_back(msg);
        Ok(())
    }

    /// استقبال رسالة
    pub fn receive(&mut self, pid: ProcessId) -> Option<Message> {
        self.mailboxes.get_mut(&pid).and_then(|mailbox| mailbox.pop_front())
    }

    /// Put a message taken by `receive` back at the FRONT of `pid`'s mailbox, so
    /// it is the next one delivered (B-6: a receive whose copy-out to user memory
    /// failed must not lose the message). Bypasses the capacity check on purpose:
    /// the slot was just vacated by the matching `receive`. Only the mailbox's
    /// owner receives from it, so FIFO order is preserved.
    pub fn requeue_front(&mut self, pid: ProcessId, msg: Message) {
        self.mailboxes.entry(pid).or_insert_with(VecDeque::new).push_front(msg);
    }

    /// استقبال من قناة
    pub fn receive_from_channel(&mut self, channel_id: u64) -> Option<Message> {
        for channel in &mut self.channels {
            if channel.id == channel_id {
                return channel.receive();
            }
        }
        None
    }

    /// إرسال إلى قناة
    pub fn send_to_channel(&mut self, channel_id: u64, msg: Message) -> Result<(), IpcError> {
        for channel in &mut self.channels {
            if channel.id == channel_id {
                return channel.send(msg);
            }
        }
        Err(IpcError::ChannelNotFound)
    }

    /// تسجيل صندوق بريد لعملية
    pub fn register_mailbox(&mut self, pid: ProcessId) {
        self.mailboxes.entry(pid).or_insert_with(VecDeque::new);
    }

    /// Drop a dead process's mailbox (and any undelivered messages in it).
    pub fn cleanup_process(&mut self, pid: ProcessId) {
        self.mailboxes.remove(&pid);
    }
}

lazy_static! {
    /// Global IPC manager
    pub static ref IPC_MANAGER: Mutex<IpcManager> = Mutex::new(IpcManager::new());
}

/// Initialize IPC system
pub fn init() {
    // Register kernel mailbox (pid = 0)
    IPC_MANAGER.lock().register_mailbox(0);
}

/// Create channel
pub fn create_channel() -> u64 {
    IPC_MANAGER.lock().create_channel()
}

/// Send message
pub fn send(sender: ProcessId, receiver: ProcessId, data: Vec<u8>) -> Result<(), IpcError> {
    let msg = Message::new(sender, receiver, MessageType::Request, data);
    IPC_MANAGER.lock().send_direct(msg)
}

/// Receive message
pub fn receive(pid: ProcessId) -> Option<Message> {
    IPC_MANAGER.lock().receive(pid)
}

/// Get channel count
pub fn channel_count() -> usize {
    IPC_MANAGER.lock().channels.len()
}

/// Get total queued messages
pub fn total_messages() -> usize {
    let manager = IPC_MANAGER.lock();
    let channel_msgs: usize = manager.channels.iter().map(|c| c.pending_count()).sum();
    let mailbox_msgs: usize = manager.mailboxes.iter().map(|(_, m)| m.len()).sum();
    channel_msgs + mailbox_msgs
}

/// Drop a dead process's mailbox (called from the process-exit cleanup path).
pub fn cleanup_process(pid: ProcessId) {
    IPC_MANAGER.lock().cleanup_process(pid);
}

/// Number of live process mailboxes (diagnostics: detects per-process leaks).
pub fn mailbox_count() -> usize {
    IPC_MANAGER.lock().mailboxes.len()
}

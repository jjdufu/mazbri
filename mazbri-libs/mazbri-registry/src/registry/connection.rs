use std::sync::atomic::{AtomicBool, Ordering};

/// 配置中心心跳连通状态（仅区分已连与断连）。
#[derive(Default)]
pub struct ConnectionManager {
    connected: AtomicBool,
}

impl ConnectionManager {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            connected: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn mark_connected(&self) {
        self.connected.store(true, Ordering::Release);
    }

    pub fn mark_disconnected(&self) {
        self.connected.store(false, Ordering::Release);
    }
}

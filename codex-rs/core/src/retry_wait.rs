//! 每个会话只唤醒已登记的退避等待。请求仍在原采样协程执行，不创建新回合。
//! 登记先于通知，等待结束或协程取消时由守卫移除；锁不跨 await。
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::MutexGuard;

use codex_protocol::stream_recovery::StreamRecovery;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::codex_thread::CodexThread;

/// 只表示唤醒操作的结果，不代表模型已经恢复输出。
#[derive(Debug, PartialEq, Eq)]
pub enum RetryNowStatus {
    Accepted,
    Stale,
    Blocked,
}

struct Slot {
    turn_id: String,
    attempt: u64,
    retry_at: Instant,
    blocked: bool,
    wake: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
pub(crate) struct RetryWaits(Mutex<HashMap<String, Slot>>);

pub(crate) struct RetryWait<'a> {
    owner: &'a RetryWaits,
    request_id: String,
    retry_at: Instant,
    wake: oneshot::Receiver<()>,
}

impl RetryWaits {
    fn slots(&self) -> MutexGuard<'_, HashMap<String, Slot>> {
        self.0.lock().expect("retry wait registry poisoned")
    }

    /// 服务端给定的等待不可提前结束；入口是否可用由内核决定。
    pub(crate) fn register(
        &self,
        turn_id: &str,
        recovery: &mut StreamRecovery,
        retry_at: Instant,
        blocked: bool,
    ) -> RetryWait<'_> {
        let (wake, receiver) = oneshot::channel();
        recovery.can_retry_now = Some(!blocked);
        let request_id = recovery.request_id.clone();
        let slot = Slot {
            turn_id: turn_id.to_owned(),
            attempt: recovery.attempt,
            retry_at,
            blocked,
            wake: Some(wake),
        };
        // 请求标识由内核生成，同一请求的重试按顺序执行。
        let previous = self.slots().insert(request_id.clone(), slot);
        debug_assert!(previous.is_none());
        RetryWait {
            owner: self,
            request_id,
            retry_at,
            wake: receiver,
        }
    }

    pub(crate) fn wake(&self, turn_id: &str, request_id: &str, attempt: u64) -> RetryNowStatus {
        let mut slots = self.slots();
        let Some(slot) = slots.get_mut(request_id) else {
            return RetryNowStatus::Stale;
        };
        if slot.turn_id != turn_id || slot.attempt != attempt || Instant::now() >= slot.retry_at {
            return RetryNowStatus::Stale;
        }
        if slot.blocked {
            return RetryNowStatus::Blocked;
        }
        let Some(wake) = slot.wake.take() else {
            return RetryNowStatus::Stale;
        };
        if wake.send(()).is_ok() {
            RetryNowStatus::Accepted
        } else {
            RetryNowStatus::Stale
        }
    }
}

impl RetryWait<'_> {
    /// 任一触发源只能让同一个等待完成一次，随后仍由调用方复查预算。
    pub(crate) async fn wait(mut self) {
        tokio::select! {
            () = tokio::time::sleep_until(self.retry_at) => {},
            Ok(()) = &mut self.wake => {},
        }
    }
}

impl Drop for RetryWait<'_> {
    fn drop(&mut self) {
        self.owner.slots().remove(&self.request_id);
    }
}

impl CodexThread {
    /// 线程实例隔离不同会话，轮次、请求和次数防止旧卡片误唤醒。
    pub fn retry_now(&self, turn_id: &str, request_id: &str, attempt: u64) -> RetryNowStatus {
        self.session.retry_waits.wake(turn_id, request_id, attempt)
    }
}

//! 本机 stdio 宿主的电源边沿只更新连接代次，不能作为请求失败、工具结束或允许重发的证据。
use std::sync::LazyLock;
use std::time::Duration;
use std::time::SystemTime;

use tokio::sync::watch;

#[derive(Default)]
struct Wake {
    generation: u64,
    resumed_at_ms: u64,
}

static LAST_WAKE: LazyLock<watch::Sender<Wake>> =
    LazyLock::new(|| watch::Sender::new(Wake::default()));

/// 只由已初始化的本机 stdio 连接调用。迟到或重复通知不得唤醒下一次退避。
pub fn desktop_system_wake(resumed_at_ms: u64) {
    if publish(&LAST_WAKE, resumed_at_ms, SystemTime::now) {
        tracing::info!("system/wake: invalidated cached model connections");
    }
}

fn publish(
    sender: &watch::Sender<Wake>,
    resumed_at_ms: u64,
    now: impl FnOnce() -> SystemTime,
) -> bool {
    sender.send_if_modified(|previous| {
        let now = match now().duration_since(SystemTime::UNIX_EPOCH) {
            Ok(time) => time.as_millis() as u64,
            Err(error) => {
                tracing::warn!(%error, "system/wake: clock before epoch");
                return false;
            }
        };
        if resumed_at_ms > now || now - resumed_at_ms > 30_000 {
            return false;
        }
        // 校时倒拨后仍需更换连接代次。时钟未倒拨时继续丢弃重复或乱序时间。
        if resumed_at_ms <= previous.resumed_at_ms && previous.resumed_at_ms <= now {
            return false;
        }
        *previous = Wake {
            generation: previous.generation.wrapping_add(1),
            resumed_at_ms,
        };
        true
    })
}

/// 已打开的响应继续由原来的读循环持有，下一次采样不得复用睡前连接。
pub(crate) fn generation() -> u64 {
    LAST_WAKE.borrow().generation
}

/// 仅提前结束已经登记的本地网络等待，服务端退避、容量和限流等待仍走原时钟。
pub(crate) struct NetworkWait {
    receiver: watch::Receiver<Wake>,
    generation: u64,
    started: SystemTime,
}

impl NetworkWait {
    pub(crate) fn capture() -> Self {
        Self::capture_from(&LAST_WAKE, SystemTime::now)
    }

    fn capture_from(sender: &watch::Sender<Wake>, now: impl FnOnce() -> SystemTime) -> Self {
        let receiver = sender.subscribe();
        let generation = receiver.borrow().generation;
        Self {
            receiver,
            generation,
            started: now(),
        }
    }

    pub(crate) async fn wait(self, eligible: bool, original: impl Future<Output = ()>) {
        let Self {
            mut receiver,
            generation,
            started,
        } = self;
        tokio::select! {
            biased;
            () = original => {}
            changed = receiver.wait_for(|wake| {
                wake.generation != generation
                    && SystemTime::UNIX_EPOCH
                        .checked_add(Duration::from_millis(wake.resumed_at_ms))
                        .is_some_and(|resumed| resumed > started)
            }), if eligible => {
                // 进程级发送端不会关闭；不从错误回包推断恢复。
                changed.expect("desktop power sender is process-scoped");
                tracing::info!("system/wake: resumed local connection backoff");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wall_time(ms: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
    }

    #[tokio::test(start_paused = true)]
    async fn wake_only_advances_preexisting_network_waits() {
        let sender = watch::Sender::new(Wake::default());
        let waiting = |ms| NetworkWait::capture_from(&sender, || wall_time(ms));
        let earlier = waiting(100);
        let limited = waiting(100);
        let newer = waiting(400);
        assert!(publish(&sender, 300, || wall_time(401)));
        assert!(!publish(&sender, 300, || wall_time(402)));
        assert!(!publish(&sender, 301, || wall_time(40_000)));
        assert!(!publish(&sender, 800, || wall_time(401)));
        let check = |slot: NetworkWait, allowed| {
            tokio::time::timeout(
                Duration::from_millis(10),
                slot.wait(allowed, std::future::pending()),
            )
        };
        assert!(check(earlier, true).await.is_ok());
        assert!(check(limited, false).await.is_err());
        assert!(check(newer, true).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn clock_rollback_does_not_reuse_wake_or_freeze_connection_generation() {
        let sender = watch::Sender::new(Wake::default());
        assert!(publish(&sender, 40_000, || wall_time(40_001)));
        let generation = sender.borrow().generation;

        let waiting = NetworkWait::capture_from(&sender, || wall_time(100));
        let original = tokio::time::sleep(Duration::from_secs(10));
        let wait = waiting.wait(true, original);
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());

        assert!(publish(&sender, 200, || wall_time(201)));
        assert_eq!(sender.borrow().generation, generation + 1);
        assert!(!publish(&sender, 200, || wall_time(202)));
        assert!(futures::poll!(&mut wait).is_ready());
    }
}

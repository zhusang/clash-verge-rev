use crate::{config::Config, feat, singleton, utils::resolve::is_resolve_done};
use anyhow::Result;
use clash_verge_logging::{Type, logging};
use delay_timer::prelude::{DelayTimer, DelayTimerBuilder};
use parking_lot::RwLock;
use smartstring::alias::String;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

type TaskID = u64;

#[derive(Debug, Clone)]
pub struct TimerTask {
    pub task_id: TaskID,
}

pub struct Timer {
    /// cron manager
    pub delay_timer: Arc<RwLock<DelayTimer>>,

    /// save the current state - using RwLock for better read concurrency
    pub timer_map: Arc<RwLock<HashMap<String, TimerTask>>>,

    /// increment id - atomic counter for better performance
    pub timer_count: AtomicU64,

    /// Flag to mark if timer is initialized - atomic for better performance
    initialized: AtomicBool,
    // Subscription refresh must never remove the independent lightweight timer.
    subscriptions: RwLock<HashMap<String, Schedule>>,
    wake: Notify,
}

// Use singleton macro
singleton!(Timer, TIMER_INSTANCE);

impl Timer {
    fn new() -> Self {
        Self {
            delay_timer: Arc::new(RwLock::new(DelayTimerBuilder::default().build())),
            timer_map: Arc::new(RwLock::new(HashMap::new())),
            timer_count: AtomicU64::new(1),
            initialized: AtomicBool::new(false),
            subscriptions: RwLock::new(HashMap::new()),
            wake: Notify::new(),
        }
    }

    /// Initialize timer with better error handling and atomic operations
    pub async fn init(&'static self) -> Result<()> {
        if !self.initialized.swap(true, Ordering::SeqCst) {
            self.refresh().await?;
            tauri::async_runtime::spawn(self.run());
        }
        Ok(())
    }

    pub async fn refresh(&self) -> Result<()> {
        let profiles = Config::profiles().await;
        let mut tasks = self.subscriptions.write();
        let snapshot = profiles.data_arc();
        let now = chrono::Utc::now().timestamp();
        let mut next = HashMap::new();
        for item in snapshot.get_items().into_iter().flatten() {
            if let Some(uid) = &item.uid
                && let Some(task) = Schedule::new(item, now, tasks.get(uid))
            {
                next.insert(uid.clone(), task);
            }
        }
        *tasks = next;
        self.wake.notify_one();
        Ok(())
    }

    pub fn get_next_update_time(&self, uid: &str) -> Option<i64> {
        self.subscriptions.read().get(uid).map(|s| s.next)
    }

    async fn run(&'static self) {
        while !is_resolve_done() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        loop {
            let now = chrono::Utc::now().timestamp();
            // Recheck wall-clock time after suspend/resume as well as on config changes.
            let mut sleep_secs = 60;
            let mut due = Vec::new();
            {
                let mut tasks = self.subscriptions.write();
                for (uid, task) in tasks.iter_mut() {
                    if task.running {
                        continue;
                    }
                    if task.next <= now {
                        task.running = true;
                        due.push(uid.clone());
                    } else {
                        sleep_secs = sleep_secs.min(task.next.saturating_sub(now) as u64);
                    }
                }
            }
            for uid in due {
                tauri::async_runtime::spawn(async move {
                    super::handle::Handle::notify_profile_update_started(&uid);
                    // Requests have their own timeout. Never cancel a file/runtime commit.
                    if let Err(e) = feat::update_profile(&uid, None, true, false, false).await {
                        logging!(warn, Type::Timer, "定时更新失败 {uid}: {e}");
                    }
                    if let Some(task) = self.subscriptions.write().get_mut(&uid) {
                        task.running = false;
                        let now = chrono::Utc::now().timestamp();
                        if task.next <= now {
                            // Failed downloads must not spin or change the last success time.
                            task.next = now.saturating_add(task.interval);
                        }
                    }
                    super::handle::Handle::notify_profile_update_completed(&uid);
                    self.wake.notify_one();
                });
            }
            tokio::select! {
                () = self.wake.notified() => {},
                () = tokio::time::sleep(Duration::from_secs(sleep_secs)) => {},
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Schedule {
    interval: i64,
    updated: Option<usize>,
    next: i64,
    running: bool,
}

impl Schedule {
    fn new(profile: &crate::config::PrfItem, now: i64, previous: Option<&Self>) -> Option<Self> {
        let option = profile.option.as_ref()?;
        if profile.itype.as_deref() != Some("remote") || option.allow_auto_update == Some(false) {
            return None;
        }
        let interval = i64::try_from(option.update_interval?).ok()?.checked_mul(60)?;
        if interval == 0 {
            return None;
        }
        let updated = profile.updated;
        if let Some(old) = previous
            && old.interval == interval
            && old.updated == updated
        {
            return Some(*old);
        }
        let base = updated
            .and_then(|n| i64::try_from(n).ok())
            .filter(|&t| t > 0 && t <= now)
            .unwrap_or(now);
        Some(Self {
            interval,
            updated,
            next: base.saturating_add(interval).max(now),
            running: previous.is_some_and(|s| s.running),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PrfItem, PrfOption};
    #[test]
    fn first_delay_tracks_last_success_and_disabled_profiles_stay_off() -> Result<()> {
        let mut p = PrfItem {
            itype: Some("remote".into()),
            updated: Some(1000),
            option: Some(PrfOption {
                update_interval: Some(60),
                ..Default::default()
            }),
            ..Default::default()
        };
        let task = Schedule::new(&p, 2800, None).ok_or_else(|| anyhow::anyhow!("no schedule"))?;
        assert_eq!(task.next, 4600);
        assert_eq!(Schedule::new(&p, 4700, None).map(|t| t.next), Some(4700));
        assert_eq!(Schedule::new(&p, 500, None).map(|t| t.next), Some(4100));
        p.updated = Some(2750);
        assert_eq!(Schedule::new(&p, 2800, Some(&task)).map(|t| t.next), Some(6350));
        p.option = Some(PrfOption {
            allow_auto_update: Some(false),
            update_interval: Some(60),
            ..Default::default()
        });
        assert!(Schedule::new(&p, 2800, Some(&task)).is_none());
        p.option = Some(PrfOption {
            update_interval: Some(u64::MAX),
            ..Default::default()
        });
        assert!(Schedule::new(&p, 2800, None).is_none());
        Ok(())
    }
}

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use morrow_ipc_dispatcher::session::WindowKey;

use super::{
    async_ipc::ActiveSpokeGuard, handlers::CoreSpokeHost, now_epoch_ms, LiveCore, PlatformEffects,
};

const STARTUP_DELAY: Duration = Duration::from_secs(3);
const MAX_IDLE_WAIT_MS: u64 = 60_000;

#[derive(Default)]
pub(crate) struct SkillScheduleWakeState {
    pub(crate) dirty: bool,
    pub(crate) stop: bool,
    pub(crate) active_cancel: Option<Arc<AtomicBool>>,
}

#[derive(Default)]
pub(crate) struct SkillScheduleWake {
    pub(crate) state: Mutex<SkillScheduleWakeState>,
    pub(crate) cv: Condvar,
}

impl SkillScheduleWake {
    pub(crate) fn notify(&self) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.dirty = true;
        self.cv.notify_all();
    }

    pub(crate) fn cancel_and_notify(&self) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.dirty = true;
        if let Some(ref flag) = guard.active_cancel {
            flag.store(true, Ordering::SeqCst);
        }
        self.cv.notify_all();
    }

    pub(crate) fn stop_and_cancel(&self) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.stop = true;
        if let Some(ref flag) = guard.active_cancel {
            flag.store(true, Ordering::SeqCst);
        }
        self.cv.notify_all();
    }

    fn is_stopping(&self) -> bool {
        let guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.stop
    }

    pub(super) fn arm_cancel(&self) -> Option<Arc<AtomicBool>> {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.stop {
            return None;
        }
        guard.dirty = false;
        let flag = Arc::new(AtomicBool::new(false));
        guard.active_cancel = Some(Arc::clone(&flag));
        Some(flag)
    }

    fn disarm_cancel(&self) {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.active_cancel = None;
    }
}

pub(crate) struct SkillScheduleThreadGuard {
    wake: Arc<SkillScheduleWake>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl SkillScheduleThreadGuard {
    pub(crate) fn new(wake: Arc<SkillScheduleWake>, handle: JoinHandle<()>) -> Self {
        Self {
            wake,
            handle: Mutex::new(Some(handle)),
        }
    }
}

impl Drop for SkillScheduleThreadGuard {
    fn drop(&mut self) {
        self.wake.stop_and_cancel();
        let handle = match self.handle.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn wait_for_startup_ready_or_timeout<E: PlatformEffects>(core: &LiveCore<E>) -> bool {
    let deadline = Instant::now() + STARTUP_DELAY;
    loop {
        if core.with_state(|state| state.updater.startup_ready()) {
            return true;
        }
        let mut guard = match core.skill_schedule_wake.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.stop {
            return false;
        }
        if guard.dirty {
            guard.dirty = false;
            drop(guard);
            continue;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let _ = core
            .skill_schedule_wake
            .cv
            .wait_timeout(guard, deadline - now);
    }
}

pub(crate) fn skill_schedule_loop<E: PlatformEffects>(core: LiveCore<E>) {
    if !core.live_sqlite {
        return;
    }
    if !wait_for_startup_ready_or_timeout(&core) {
        return;
    }

    loop {
        let gate_closed = core.admit_unless_quiescent().is_err();
        let bg_tick = if gate_closed {
            None
        } else {
            core.enter_bg_db_tick()
        };
        if gate_closed || bg_tick.is_none() {
            let mut guard = match core.skill_schedule_wake.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.stop {
                break;
            }
            if guard.dirty {
                guard.dirty = false;
                if !core.is_bg_db_detached() && core.admit_unless_quiescent().is_ok() {
                    continue;
                }
            }
            drop(core.skill_schedule_wake.cv.wait(guard));
            continue;
        }
        let _bg_tick = bg_tick;

        let Some(tick_cancel) = core.skill_schedule_wake.arm_cancel() else {
            break;
        };
        let active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
        if core.admit_unless_quiescent().is_err() || core.is_bg_db_detached() {
            drop(active_guard);
            drop(_bg_tick);
            core.skill_schedule_wake.disarm_cancel();
            core.notify_updater_gate_watch();
            continue;
        }

        let stop_flag = Arc::clone(&tick_cancel);
        let wake_ref = Arc::clone(&core.skill_schedule_wake);
        let should_stop = || {
            stop_flag.load(Ordering::Acquire)
                || wake_ref.is_stopping()
                || core.admit_unless_quiescent().is_err()
                || core.is_bg_db_detached()
        };
        let outcome = {
            let mut host = CoreSpokeHost::new(&core, WindowKey::Main);
            host.cancellation = Some(Arc::clone(&tick_cancel));
            morrow_ai_assistant::pump_due_schedules(&mut host, now_epoch_ms(), &should_stop)
        };
        core.skill_schedule_wake.disarm_cancel();
        drop(active_guard);
        drop(_bg_tick);
        core.notify_updater_gate_watch();

        if outcome.cancelled {
            let mut guard = match core.skill_schedule_wake.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.stop {
                break;
            }
            guard.dirty = false;
            drop(guard);
            continue;
        }

        let mut guard = match core.skill_schedule_wake.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.stop {
            break;
        }
        if guard.dirty {
            guard.dirty = false;
            continue;
        }
        match outcome.next_due_ms {
            None => {
                drop(core.skill_schedule_wake.cv.wait(guard));
            }
            Some(ts) => {
                let wait_ms = ts.saturating_sub(now_epoch_ms()).clamp(1, MAX_IDLE_WAIT_MS);
                let _ = core
                    .skill_schedule_wake
                    .cv
                    .wait_timeout(guard, Duration::from_millis(wait_ms));
            }
        }
    }
}

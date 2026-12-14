#![forbid(unsafe_code)]

pub mod actions;
pub mod credential_commit;
pub mod discovery;
pub mod idle;
pub mod ipc;
pub mod oauth_google;
pub mod provider;
pub mod queue;
pub mod storage;
pub mod transfer_io;
pub mod transport;

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{LazyLock, Mutex, MutexGuard};

    const TEST_ENV_KEYS: [&str; 4] = [
        "MORROW_MAIL_TEST_LOOPBACK_JSON",
        "MORROW_GOOGLE_OAUTH_JSON",
        "MORROW_GOOGLE_OAUTH_FILE",
        "GOOGLE_DESKTOP_OAUTH_JSON",
    ];

    static GLOBAL_STATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    pub(crate) struct GlobalTestGuard {
        _lock: MutexGuard<'static, ()>,
        env_restore: Vec<(&'static str, Option<String>)>,
    }

    impl GlobalTestGuard {
        pub(crate) fn acquire() -> Self {
            let lock = GLOBAL_STATE_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let env_restore = TEST_ENV_KEYS
                .iter()
                .map(|&k| (k, std::env::var(k).ok()))
                .collect();
            crate::transport::set_online(true);
            Self {
                _lock: lock,
                env_restore,
            }
        }

        pub(crate) fn set_env(&mut self, key: &'static str, val: Option<&str>) {
            if !self.env_restore.iter().any(|(k, _)| *k == key) {
                self.env_restore.push((key, std::env::var(key).ok()));
            }
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }

    impl Drop for GlobalTestGuard {
        fn drop(&mut self) {
            for (key, prev) in self.env_restore.iter().rev() {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
            crate::transport::set_online(true);
        }
    }
}

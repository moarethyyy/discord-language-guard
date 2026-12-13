pub mod detect;
pub mod host;

pub(crate) mod bot;
pub(crate) mod config;
pub(crate) mod github;
pub(crate) mod metrics;
pub(crate) mod state;

pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

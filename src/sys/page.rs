//! Which page load owns a process, terminal, watcher or HTTP stream.
//!
//! The ids handed to a page mean nothing to the next one, so whatever a page started is released
//! when it reloads, navigates away or its window closes. Sidecars belong to the app instead and
//! outlive page loads.

use crate::sys::lock;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct PageLoads {
    current: HashMap<String, u64>,
    shutting_down: bool,
}

static LOADS: OnceLock<Mutex<PageLoads>> = OnceLock::new();

fn loads() -> &'static Mutex<PageLoads> {
    LOADS.get_or_init(Mutex::default)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageOwner {
    label: String,
    load: u64,
}

impl PageOwner {
    /// The page currently loaded in window `label`.
    pub fn current(label: &str) -> Self {
        let load = lock(loads()).current.get(label).copied().unwrap_or(0);
        Self {
            label: label.to_string(),
            load,
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// False once the page was replaced or closed, or the app is quitting. Registries check this
    /// under their own lock before inserting, so a late `exec.spawn` cannot outlive its page.
    pub fn is_live(&self) -> bool {
        let loads = lock(loads());
        !loads.shutting_down && loads.current.get(&self.label).copied().unwrap_or(0) == self.load
    }
}

/// Marks everything started so far by window `label` as abandoned.
pub fn retire(label: &str) {
    *lock(loads()).current.entry(label.to_string()).or_insert(0) += 1;
}

/// Refuses new registrations from now on; the app is quitting.
pub fn shut_down() {
    lock(loads()).shutting_down = true;
}

#[cfg(not(feature = "net-reqwest"))]
pub fn is_shutting_down() -> bool {
    lock(loads()).shutting_down
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_a_window_only_abandons_its_own_earlier_loads() {
        let first = PageOwner::current("page-test-a");
        let other = PageOwner::current("page-test-b");
        assert!(first.is_live());

        retire("page-test-a");
        assert!(!first.is_live());
        assert!(other.is_live());

        let second = PageOwner::current("page-test-a");
        assert!(second.is_live());
        assert_ne!(first, second);
    }
}

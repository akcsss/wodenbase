//! Scheduling hints for query workers and background maintenance.

use crate::util::workload::Priority;

#[cfg(test)]
thread_local! {
    static NATIVE_INITIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static WORKER_SWITCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(target_os = "macos")]
fn macos_query_qos(priority: crate::util::workload::Priority) -> (libc::qos_class_t, i32) {
    // BACKGROUND also throttles disk I/O and favors efficiency cores. A
    // transient admission competitor must not impose that policy for an
    // entire foreground scan or on helpers inheriting the parent's QoS.
    // Preserve CPU ordering within DEFAULT without changing the I/O class.
    match priority {
        Priority::High => (libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0),
        Priority::Normal => (libc::qos_class_t::QOS_CLASS_DEFAULT, 0),
        Priority::Low => (libc::qos_class_t::QOS_CLASS_DEFAULT, -5),
    }
}

/// Apply a cost class only to a newly created query helper. Reused blocking
/// workers and connection reactors must never use this API: Linux cannot
/// reliably raise an unprivileged thread's niceness back after a LOW task.
pub(crate) fn initialize_native_query_priority(priority: Priority) {
    // The source and its fused consumer may both enter the same helper.
    // The thread belongs to one statement for its entire lifetime.
    thread_local! {
        static INITIALIZED: std::cell::OnceCell<()> = const { std::cell::OnceCell::new() };
    }
    INITIALIZED.with(|once| {
        once.get_or_init(|| set_native_query_priority(priority));
    });
}

fn set_native_query_priority(priority: Priority) {
    #[cfg(test)]
    NATIVE_INITIALIZATIONS.set(NATIVE_INITIALIZATIONS.get() + 1);
    #[cfg(not(target_os = "macos"))]
    if priority == Priority::Normal && !crate::util::workload::higher_priority_demand(priority) {
        return;
    }
    #[cfg(target_os = "macos")]
    unsafe {
        // A fresh helper can inherit a background parent even after the
        // competing request has finished. Always establish its query class.
        let (qos, relative) = macos_query_qos(priority);
        libc::pthread_set_qos_class_self_np(qos, relative);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        let nice = match priority {
            Priority::High => 0,
            Priority::Normal => 5,
            Priority::Low => 10,
        };
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, nice);
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            THREAD_PRIORITY_LOWEST, THREAD_PRIORITY_NORMAL,
        };
        let value = match priority {
            Priority::High => THREAD_PRIORITY_NORMAL,
            Priority::Normal => THREAD_PRIORITY_BELOW_NORMAL,
            Priority::Low => THREAD_PRIORITY_LOWEST,
        };
        SetThreadPriority(GetCurrentThread(), value);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod query_qos_tests {
    use crate::util::workload::{Priority, Ticket};

    fn qos() -> (u32, i32) {
        let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
        let mut relative = 0;
        assert_eq!(
            unsafe {
                libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut relative)
            },
            0
        );
        (class as u32, relative)
    }

    #[test]
    fn native_query_helpers_do_not_inherit_background_io_throttling() {
        crate::util::thread_spawn::spawn(|| {
            assert!(!crate::util::workload::higher_priority_demand(
                Priority::Low
            ));
            assert_eq!(
                unsafe {
                    libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0)
                },
                0
            );
            super::initialize_native_query_priority(Priority::Low);
            assert_eq!(
                qos().0 as u32,
                libc::qos_class_t::QOS_CLASS_DEFAULT as u32,
                "a foreground query must clear inherited background disk throttling"
            );
        })
        .join()
        .unwrap();
    }

    #[test]
    fn query_cost_priority_preserves_default_io_class_and_restores_pool_worker() {
        let high = Ticket::new(Priority::High, false);
        let _high = high.acquire_sync(|| Ok(())).unwrap();
        crate::util::thread_spawn::spawn(|| {
            let mut worker = super::WorkerPriority::new();
            let original = qos();
            {
                worker.switch(Priority::Low);
                let low = qos();
                assert_eq!(low.0 as u32, libc::qos_class_t::QOS_CLASS_DEFAULT as u32);
                assert!(
                    low.1 < original.1,
                    "LOW retains a lower CPU scheduling offset"
                );
            }
            worker.switch(Priority::High);
            assert_eq!(qos(), original);
            let native = crate::util::thread_spawn::spawn(|| {
                super::initialize_native_query_priority(Priority::Low);
                qos()
            })
            .join()
            .unwrap();
            assert_eq!(native.0 as u32, libc::qos_class_t::QOS_CLASS_DEFAULT as u32);
            assert!(native.1 < original.1);
            assert_eq!(qos(), original, "a fresh helper must not demote its caller");
        })
        .join()
        .unwrap();
    }
}

/// Lower the calling thread's scheduling priority. This is a best-effort
/// hint; admission and correctness never depend on the operating system
/// accepting a scheduling preference.
pub(crate) fn lower_current_thread_priority() {
    #[cfg(target_os = "macos")]
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        // Linux niceness is per thread. Use the explicit TID so this cannot
        // lower the priority of the server's foreground request threads.
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 10);
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn cost_classes_only_change_fresh_helpers() {
        use crate::util::workload::Priority;
        let parent_tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t;
        let before = unsafe { libc::getpriority(libc::PRIO_PROCESS, parent_tid) };
        let high = crate::util::workload::Ticket::new(Priority::High, false);
        let _high = high.acquire_sync(|| Ok(())).unwrap();
        for (priority, minimum) in [(Priority::Normal, 5), (Priority::Low, 10)] {
            let actual = crate::util::thread_spawn::spawn(move || {
                super::initialize_native_query_priority(priority);
                let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t;
                unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) }
            })
            .join()
            .unwrap();
            assert!(actual >= minimum);
        }
        assert_eq!(
            unsafe { libc::getpriority(libc::PRIO_PROCESS, parent_tid) },
            before
        );
    }

    #[test]
    fn lowers_only_the_calling_thread() {
        let main_tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t;
        let before = unsafe { libc::getpriority(libc::PRIO_PROCESS, main_tid) };
        let lowered = crate::util::thread_spawn::spawn(|| {
            super::lower_current_thread_priority();
            let tid = unsafe { libc::syscall(libc::SYS_gettid) } as libc::id_t;
            unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) }
        })
        .join()
        .unwrap();
        assert!(lowered >= 10);
        assert_eq!(
            unsafe { libc::getpriority(libc::PRIO_PROCESS, main_tid) },
            before
        );
    }
}

// Cache the effective OS policy, since several SQL classes can map to it.
// Baseline is DEFAULT/0 on macOS, OTHER on Linux and NORMAL on Windows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    Baseline,
    Low,
    #[cfg(windows)]
    BelowNormal,
}

impl Policy {
    fn for_task(priority: Priority) -> Self {
        if priority == Priority::Low {
            return Self::Low;
        }
        #[cfg(any(target_os = "linux", windows))]
        if priority == Priority::Normal && crate::util::workload::higher_priority_demand(priority) {
            #[cfg(target_os = "linux")]
            return Self::Low;
            #[cfg(windows)]
            return Self::BelowNormal;
        }
        Self::Baseline
    }

    fn apply(self) -> bool {
        #[cfg(test)]
        WORKER_SWITCHES.set(WORKER_SWITCHES.get() + 1);
        #[cfg(target_os = "macos")]
        unsafe {
            let relative = if self == Self::Low { -5 } else { 0 };
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_DEFAULT, relative) == 0
        }
        #[cfg(target_os = "linux")]
        unsafe {
            // pid 0 addresses the calling thread. Never change nice on a reused thread.
            let policy = if self == Self::Low {
                libc::SCHED_BATCH
            } else {
                libc::SCHED_OTHER
            };
            let parameter: libc::sched_param = std::mem::zeroed();
            libc::sched_setscheduler(0, policy, &parameter) == 0
        }
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                THREAD_PRIORITY_LOWEST, THREAD_PRIORITY_NORMAL,
            };
            let priority = match self {
                Self::Baseline => THREAD_PRIORITY_NORMAL,
                Self::BelowNormal => THREAD_PRIORITY_BELOW_NORMAL,
                Self::Low => THREAD_PRIORITY_LOWEST,
            };
            SetThreadPriority(GetCurrentThread(), priority) != 0
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        false
    }
}

/// Owned by one blocking worker, including across idle parks. Leave workers
/// with unsupported policies alone. Only cache successful transitions.
pub(super) struct WorkerPriority {
    current: Option<Policy>,
}

impl WorkerPriority {
    pub(super) fn new() -> Self {
        if !crate::util::workload::enabled() {
            return Self { current: None };
        }
        Self::initialize()
    }

    fn initialize() -> Self {
        #[cfg(target_os = "macos")]
        let managed = Policy::Baseline.apply();
        #[cfg(target_os = "linux")]
        let managed = unsafe { libc::sched_getscheduler(0) == libc::SCHED_OTHER };
        #[cfg(windows)]
        let managed = unsafe {
            use windows_sys::Win32::System::Threading::{
                GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_NORMAL,
            };
            GetThreadPriority(GetCurrentThread()) == THREAD_PRIORITY_NORMAL
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let managed = false;
        Self {
            current: managed.then_some(Policy::Baseline),
        }
    }

    fn switch(&mut self, priority: Priority) {
        // A live OFF transition must undo a cached LOW hint. A worker
        // created while disabled can receive its first LOW task after ON.
        let next = if priority == Priority::High || !crate::util::workload::enabled() {
            Policy::Baseline
        } else {
            if self.current.is_none() {
                *self = Self::initialize();
            }
            Policy::for_task(priority)
        };
        let Some(current) = self.current else { return };
        if next != current && next.apply() {
            self.current = Some(next);
        }
    }

    pub(super) fn run<T>(
        &mut self,
        priority: Priority,
        f: impl FnOnce() -> T,
    ) -> std::thread::Result<T> {
        self.switch(priority);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        if result.is_err() {
            self.switch(Priority::High);
        }
        result
    }
}

impl Drop for WorkerPriority {
    fn drop(&mut self) {
        self.switch(Priority::High);
    }
}

#[cfg(test)]
#[test]
fn dedicated_worker_initializes_only_once_across_nested_entries() {
    crate::util::thread_spawn::spawn(|| {
        for _ in 0..128 {
            initialize_native_query_priority(Priority::Low);
        }
        assert_eq!(NATIVE_INITIALIZATIONS.get(), 1);
    })
    .join()
    .unwrap();
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux", windows)))]
mod worker_tests {
    #[test]
    fn live_priority_toggle_reuses_workers_created_while_disabled() {
        use super::{Policy, WorkerPriority};
        use crate::util::workload::Priority;
        let disabled = &[("WB_WORKLOAD_PRIORITY_ENABLED", Some("off"))];
        let enabled = &[("WB_WORKLOAD_PRIORITY_ENABLED", Some("on"))];
        crate::util::thread_spawn::spawn(move || {
            let mut worker = crate::util::env::with_vars(disabled, WorkerPriority::new);
            assert!(worker.current.is_none());
            for (settings, expected) in [
                (enabled, Policy::Low),
                (disabled, Policy::Baseline),
                (enabled, Policy::Low),
            ] {
                crate::util::env::with_vars(settings, || worker.switch(Priority::Low));
                assert!(worker.current == Some(expected));
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn reused_worker_priority_is_restored_after_unwind() {
        use crate::util::workload::Priority;
        assert!(!crate::util::workload::higher_priority_demand(
            Priority::Low
        ));
        crate::util::thread_spawn::spawn(|| {
            let mut worker = super::WorkerPriority::new();
            #[cfg(target_os = "macos")]
            fn policy() -> (u32, i32) {
                let mut qos = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
                let mut relative = 0;
                assert_eq!(
                    unsafe {
                        libc::pthread_get_qos_class_np(
                            libc::pthread_self(),
                            &mut qos,
                            &mut relative,
                        )
                    },
                    0
                );
                (qos as u32, relative)
            }
            #[cfg(target_os = "linux")]
            fn policy() -> i32 {
                unsafe { libc::sched_getscheduler(libc::syscall(libc::SYS_gettid) as libc::pid_t) }
            }
            #[cfg(windows)]
            fn policy() -> i32 {
                use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
                unsafe { GetThreadPriority(GetCurrentThread()) }
            }
            let original = policy();
            let during = std::cell::Cell::new(original);
            let unwind = worker.run(Priority::Low, || {
                during.set(policy());
                panic!("controlled task failure");
            });
            assert!(unwind.is_err());
            #[cfg(target_os = "macos")]
            {
                assert_eq!(during.get().0, libc::qos_class_t::QOS_CLASS_DEFAULT as u32);
                assert!(during.get().1 < original.1);
            }
            #[cfg(target_os = "linux")]
            assert_eq!(during.get(), libc::SCHED_BATCH);
            #[cfg(windows)]
            assert_eq!(
                during.get(),
                windows_sys::Win32::System::Threading::THREAD_PRIORITY_LOWEST
            );
            assert_eq!(
                policy(),
                original,
                "the next task must inherit the worker's original policy"
            );
        })
        .join()
        .unwrap();
    }
}

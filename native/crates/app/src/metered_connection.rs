//! platform/meteredConnection on macOS, Linux and Windows: whether the OS reports the network path as metered, the native side of
//! meteredConnection.ts `getIsBrowserConnectionMetered`, and the `network.meteredConnection` setting over it.

#[cfg(target_os = "macos")]
use std::ffi::c_void;
#[cfg(target_os = "macos")]
use std::sync::OnceLock;

#[cfg(target_os = "macos")]
use block2::RcBlock;
use futures::channel::mpsc::UnboundedSender;

#[cfg(target_os = "macos")]
#[link(name = "Network", kind = "framework")]
unsafe extern "C" {
    fn nw_path_monitor_create() -> *mut c_void;
    fn nw_path_monitor_set_queue(monitor: *mut c_void, queue: *const c_void);
    fn nw_path_monitor_set_update_handler(monitor: *mut c_void, handler: &block2::DynBlock<dyn Fn(*mut c_void)>);
    fn nw_path_monitor_start(monitor: *mut c_void);
    fn nw_path_is_expensive(path: *mut c_void) -> bool;
    fn nw_path_is_constrained(path: *mut c_void) -> bool;
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    static _dispatch_main_q: c_void;
}

#[cfg(target_os = "macos")]
static UPDATES: OnceLock<UnboundedSender<bool>> = OnceLock::new();

/// Sends whether the current path is metered, first when the monitor starts, then on every path change.
/// Chromium's `navigator.connection` on macOS reports neither `metered` nor `saveData`; the OS knows a path is
/// metered when it is expensive (cellular, a personal hotspot) or constrained (Low Data Mode).
#[cfg(target_os = "macos")]
pub fn watch(updates: UnboundedSender<bool>) {
    if UPDATES.set(updates).is_err() {
        return;
    }
    let handler = RcBlock::new(|path: *mut c_void| {
        // SAFETY: Network.framework passes the handler a valid nw_path_t for the length of the call.
        let metered = unsafe { nw_path_is_expensive(path) || nw_path_is_constrained(path) };
        if let Some(updates) = UPDATES.get() {
            let _ = updates.unbounded_send(metered);
        }
    });
    // SAFETY: the monitor is created here and never released; the main queue is a static, and the monitor copies the block.
    unsafe {
        let monitor = nw_path_monitor_create();
        nw_path_monitor_set_queue(monitor, &_dispatch_main_q as *const _);
        nw_path_monitor_set_update_handler(monitor, &handler);
        // The monitor runs as long as the app; it is never cancelled or released.
        nw_path_monitor_start(monitor);
    }
}

/// Chromium's `navigator.connection` on Linux reports no metered state either; as on macOS the OS decides:
/// NetworkManager's `Metered` (NMMetered) is `YES` or `GUESS_YES`. Sent first, then on every change.
#[cfg(target_os = "linux")]
pub fn watch(updates: UnboundedSender<bool>) {
    use futures::StreamExt;
    std::thread::spawn(move || {
        zbus::block_on(async {
            let Ok(system) = zbus::Connection::system().await else { return };
            let Ok(manager) = zbus::Proxy::new(&system, "org.freedesktop.NetworkManager", "/org/freedesktop/NetworkManager", "org.freedesktop.NetworkManager").await else { return };
            let is_metered = |metered: u32| matches!(metered, 1 | 3);
            if let Ok(metered) = manager.get_property::<u32>("Metered").await {
                drop(updates.unbounded_send(is_metered(metered)));
            }
            let mut changes = manager.receive_property_changed::<u32>("Metered").await;
            while let Some(change) = changes.next().await {
                let Ok(metered) = change.get().await else { continue };
                if updates.unbounded_send(is_metered(metered)).is_err() {
                    return;
                }
            }
        });
    });
}

/// Chromium on Windows (network_cost_change_notifier_win.cc): `INetworkCostManager`'s machine-wide cost, metered
/// when it is known and not unrestricted. One process-wide STA thread broadcasts the initial cost and every
/// `CostChanged` to all subscribed windows, avoiding per-window COM thread leaks.
#[cfg(target_os = "windows")]
pub fn watch(updates: UnboundedSender<bool>) {
    cost::subscribe(updates);
}

#[cfg(any(target_os = "windows", test))]
struct CostState {
    last: Option<bool>,
    subscribers: Vec<UnboundedSender<bool>>,
    running: bool,
}

/// Tracks subscribers and worker liveness independently so a failed initialization can be retried by a later
/// subscription while normal operation keeps a single worker thread.
#[cfg(any(target_os = "windows", test))]
struct CostMonitor {
    state: std::sync::Mutex<CostState>,
}

#[cfg(any(target_os = "windows", test))]
impl CostMonitor {
    const fn new() -> Self {
        Self { state: std::sync::Mutex::new(CostState { last: None, subscribers: Vec::new(), running: false }) }
    }

    fn subscribe_with(&'static self, updates: UnboundedSender<bool>, run: impl FnOnce() + Send + 'static) {
        let should_spawn = {
            let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(current) = state.last {
                let _ = updates.unbounded_send(current);
            }
            state.subscribers.push(updates);
            if state.running {
                false
            } else {
                state.running = true;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let spawned = std::thread::Builder::new().name("metered-connection".into()).spawn(move || {
            struct RunningGuard(&'static CostMonitor);
            impl Drop for RunningGuard {
                fn drop(&mut self) {
                    self.0.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).running = false;
                }
            }
            let _guard = RunningGuard(self);
            run();
        });
        if spawned.is_err() {
            self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).running = false;
        }
    }

    fn broadcast(&self, value: bool) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.last = Some(value);
        state.subscribers.retain(|sender| sender.unbounded_send(value).is_ok());
    }
}

#[cfg(target_os = "windows")]
mod cost {
    use futures::channel::mpsc::UnboundedSender;
    use windows::Win32::Networking::NetworkListManager::{
        INetworkCostManager, INetworkCostManagerEvents, INetworkCostManagerEvents_Impl, NLM_CONNECTION_COST_UNKNOWN, NLM_CONNECTION_COST_UNRESTRICTED, NLM_SOCKADDR, NetworkListManager,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IConnectionPointContainer};
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG};
    use windows::core::{Interface, implement};

    use super::CostMonitor;

    static MONITOR: CostMonitor = CostMonitor::new();

    struct ComApartment;

    impl Drop for ComApartment {
        fn drop(&mut self) {
            // SAFETY: pairs with `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() };
        }
    }

    pub(super) fn subscribe(updates: UnboundedSender<bool>) {
        MONITOR.subscribe_with(updates, || {
            if let Err(error) = watch() {
                eprintln!("[metered] INetworkCostManager: {error}");
            }
        });
    }

    #[implement(INetworkCostManagerEvents)]
    struct CostEvents;

    impl INetworkCostManagerEvents_Impl for CostEvents_Impl {
        fn CostChanged(&self, cost: u32, _: *const NLM_SOCKADDR) -> windows::core::Result<()> {
            MONITOR.broadcast(metered(cost));
            Ok(())
        }

        fn DataPlanStatusChanged(&self, _: *const NLM_SOCKADDR) -> windows::core::Result<()> {
            Ok(())
        }
    }

    pub(super) fn metered(cost: u32) -> bool {
        cost != NLM_CONNECTION_COST_UNKNOWN.0 as u32 && cost & NLM_CONNECTION_COST_UNRESTRICTED.0 as u32 == 0
    }

    fn watch() -> windows::core::Result<()> {
        // SAFETY: COM initialized on this dedicated STA thread and uninitialized via `_com` on exit;
        // `cost` is alive for GetCost and a null address asks for the machine-wide cost.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let _com = ComApartment;
            let manager: INetworkCostManager = CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL)?;
            let mut cost = 0;
            manager.GetCost(&mut cost, std::ptr::null())?;
            MONITOR.broadcast(metered(cost));
            let point = manager.cast::<IConnectionPointContainer>()?.FindConnectionPoint(&INetworkCostManagerEvents::IID)?;
            let events: INetworkCostManagerEvents = CostEvents.into();
            let cookie = point.Advise(&events)?;
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
            let _ = point.Unadvise(cookie);
        }
        Ok(())
    }
}

/// `AbstractMeteredConnectionService`: `on` always, `off` never, `auto` (or any other value) the OS state.
pub fn is_metered(setting: Option<&str>, os_metered: bool) -> bool {
    setting == Some("on") || (setting != Some("off") && os_metered)
}

#[cfg(test)]
mod tests {
    use super::is_metered;

    #[test]
    fn the_setting_overrides_the_os() {
        assert!(is_metered(Some("on"), false));
        assert!(!is_metered(Some("off"), true));
        assert!(is_metered(Some("auto"), true));
        assert!(!is_metered(Some("auto"), false));
        assert!(is_metered(None, true));
    }

    #[test]
    fn failed_cost_worker_restarts_on_later_subscription() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        static MONITOR: super::CostMonitor = super::CostMonitor::new();
        let attempts = Arc::new(AtomicUsize::new(0));

        let (failed_tx, failed_rx) = mpsc::channel();
        let (tx1, mut rx1) = futures::channel::mpsc::unbounded();
        let attempts_first = attempts.clone();
        MONITOR.subscribe_with(tx1, move || {
            attempts_first.fetch_add(1, Ordering::SeqCst);
            let _ = failed_tx.send(());
        });
        failed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while MONITOR.state.lock().unwrap().running {
            assert!(Instant::now() < deadline, "cost worker did not clear running state");
            std::thread::sleep(Duration::from_millis(5));
        }

        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (tx2, mut rx2) = futures::channel::mpsc::unbounded();
        let attempts_second = attempts.clone();
        MONITOR.subscribe_with(tx2, move || {
            attempts_second.fetch_add(1, Ordering::SeqCst);
            MONITOR.broadcast(true);
            ready_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(rx1.try_recv().unwrap());
        assert!(rx2.try_recv().unwrap());

        let (tx3, mut rx3) = futures::channel::mpsc::unbounded();
        let attempts_third = attempts.clone();
        MONITOR.subscribe_with(tx3, move || {
            attempts_third.fetch_add(1, Ordering::SeqCst);
        });
        assert!(rx3.try_recv().unwrap());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        let _ = release_tx.send(());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn connection_cost_classifies_metered_paths() {
        use windows::Win32::Networking::NetworkListManager::{NLM_CONNECTION_COST_FIXED, NLM_CONNECTION_COST_UNKNOWN, NLM_CONNECTION_COST_UNRESTRICTED, NLM_CONNECTION_COST_VARIABLE};
        assert!(!super::cost::metered(NLM_CONNECTION_COST_UNKNOWN.0 as u32));
        assert!(!super::cost::metered(NLM_CONNECTION_COST_UNRESTRICTED.0 as u32));
        assert!(super::cost::metered(NLM_CONNECTION_COST_FIXED.0 as u32));
        assert!(super::cost::metered(NLM_CONNECTION_COST_VARIABLE.0 as u32));
    }
}

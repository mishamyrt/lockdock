use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use lockdock_display::{DisplayId, DisplayInfo};
use lockdock_ipc::{CommandResult, Incoming, Response, Server};

use crate::controller::{apply_unlock, handle_request, reconcile_display_state};
use crate::display_lock::{
    clear_lock_target, lock_target, refresh_display_cache, refresh_dock_support,
};
use crate::display_state::DisplaySnapshot;
use crate::preferences::DisplayPreferences;
use crate::{log_error, log_info, Config, Result};

const DISPLAY_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DISPLAY_INFO_RETRY_INTERVAL: Duration = Duration::from_secs(15);
/// How long to wait after a failed reconcile before the poll loop tries to
/// move the Dock again, so retries do not keep grabbing the cursor.
const RECONCILE_RETRY_COOLDOWN: Duration = Duration::from_secs(5);

type DisplayInfoResult = lockdock_display::Result<HashMap<DisplayId, DisplayInfo>>;

enum Event {
    Request(Incoming),
    DisplayInfo(DisplayInfoResult),
}

#[derive(Default, PartialEq, Eq)]
enum InfoLoad {
    #[default]
    Idle,
    Loading,
    Obsolete,
}

#[derive(Default)]
struct PollState {
    /// A changed display list is acted upon only after it is observed on two
    /// consecutive polls, so reconcile does not run while macOS is still
    /// rearranging displays.
    pending_displays: Option<Vec<DisplayId>>,
    unsupported_dock_cleared: bool,
    info_retry_after: Option<Instant>,
    info_load: InfoLoad,
    reconcile_cooldown_until: Option<Instant>,
}

impl PollState {
    fn reconcile(
        &mut self,
        preferences: &DisplayPreferences,
        snapshot: &DisplaySnapshot,
    ) {
        if !refresh_dock_support() {
            if !self.unsupported_dock_cleared || lock_target().is_some() {
                match apply_unlock(preferences) {
                    Ok(()) => self.unsupported_dock_cleared = true,
                    Err(error) => log_error!("Dock unlock failed: {error}"),
                }
            }
            return;
        }
        self.unsupported_dock_cleared = false;
        if !self.in_cooldown() {
            if let Err(error) = reconcile_display_state(preferences, snapshot) {
                log_error!("Display reconcile failed: {error}");
                self.start_cooldown();
            }
        }
    }

    fn in_cooldown(&self) -> bool {
        self.reconcile_cooldown_until.is_some_and(|until| Instant::now() < until)
    }

    fn start_cooldown(&mut self) {
        self.reconcile_cooldown_until =
            Some(Instant::now() + RECONCILE_RETRY_COOLDOWN);
    }

    fn clear_cooldown(&mut self) {
        self.reconcile_cooldown_until = None;
    }
}

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_termination_signal(_signal: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_termination_handler() {
    let handler = handle_termination_signal as extern "C" fn(libc::c_int);
    unsafe {
        libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
        libc::signal(libc::SIGINT, handler as libc::sighandler_t);
    }
}

pub fn run(config: &Config) -> Result<()> {
    crate::logging::set_verbose(config.verbose);
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    install_termination_handler();
    let listener = Server::bind(&config.socket_path)?;
    let preferences = DisplayPreferences::new()?;
    let mut snapshot = DisplaySnapshot {
        displays: lockdock_display::active_displays(),
        info: HashMap::new(),
    };
    let (sender, receiver) = mpsc::channel();

    let mut poll_state = PollState::default();

    request_display_info(&mut poll_state, &sender);
    poll_state.reconcile(&preferences, &snapshot);

    log_info!("lockdock daemon listening on {}", listener.socket_path().display());

    let socket_path = listener.socket_path().to_owned();
    let ipc_sender = sender.clone();
    let accept_thread = thread::spawn(move || {
        while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            match listener.accept_incoming() {
                Ok(incoming) => {
                    if ipc_sender.send(Event::Request(incoming)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    if !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                        log_error!("IPC accept failed: {error}");
                    }
                }
            }
        }
    });

    let mut next_poll = Instant::now() + DISPLAY_POLL_INTERVAL;
    while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
        if Instant::now() >= next_poll {
            poll_display_changes(
                &preferences,
                &mut snapshot,
                &mut poll_state,
                &sender,
            );
            next_poll = Instant::now() + DISPLAY_POLL_INTERVAL;
        }

        let timeout = next_poll.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(timeout) {
            Ok(Event::Request(incoming)) => {
                handle_incoming(incoming, &preferences, &snapshot);
            }
            Ok(Event::DisplayInfo(result)) => {
                if std::mem::take(&mut poll_state.info_load) == InfoLoad::Obsolete {
                    request_display_info(&mut poll_state, &sender);
                } else if lockdock_display::active_displays() == snapshot.displays {
                    apply_display_info(&mut snapshot, &mut poll_state, result);
                    poll_state.reconcile(&preferences, &snapshot);
                } else {
                    // Let the poll loop settle the display list before retrying.
                    poll_state.info_retry_after = Some(Instant::now());
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    clear_lock_target();
    drop(receiver);
    let _ = UnixStream::connect(socket_path);
    if accept_thread.join().is_err() {
        log_error!("IPC accept thread panicked");
    }
    Ok(())
}

fn poll_display_changes(
    preferences: &DisplayPreferences,
    snapshot: &mut DisplaySnapshot,
    state: &mut PollState,
    sender: &mpsc::Sender<Event>,
) {
    let displays = lockdock_display::active_displays();
    if displays != snapshot.displays {
        if state.pending_displays.as_deref() != Some(displays.as_slice()) {
            state.pending_displays = Some(displays);
            return;
        }
        snapshot.displays = displays;
        snapshot.info.clear();
        request_display_info(state, sender);
        state.clear_cooldown();
    } else if state.info_retry_after.is_some_and(|after| Instant::now() >= after) {
        request_display_info(state, sender);
    }
    state.pending_displays = None;

    // Bounds can change without the display IDs changing.
    refresh_display_cache();
    state.reconcile(preferences, snapshot);
}

fn request_display_info(state: &mut PollState, sender: &mpsc::Sender<Event>) {
    state.info_retry_after = None;
    if state.info_load != InfoLoad::Idle {
        state.info_load = InfoLoad::Obsolete;
        return;
    }

    let sender = sender.clone();
    match thread::Builder::new().spawn(move || {
        let _ =
            sender.send(Event::DisplayInfo(lockdock_display::load_display_info()));
    }) {
        Ok(_) => state.info_load = InfoLoad::Loading,
        Err(error) => {
            log_error!("Could not start display info lookup: {error}");
            state.info_retry_after =
                Some(Instant::now() + DISPLAY_INFO_RETRY_INTERVAL);
        }
    }
}

fn apply_display_info(
    snapshot: &mut DisplaySnapshot,
    state: &mut PollState,
    result: DisplayInfoResult,
) {
    match result {
        Ok(info) => {
            snapshot.info.extend(info);
            if snapshot.displays.iter().all(|id| snapshot.info.contains_key(id)) {
                state.info_retry_after = None;
                return;
            }
        }
        Err(error) => log_error!("Display info refresh failed: {error}"),
    }
    state.info_retry_after = Some(Instant::now() + DISPLAY_INFO_RETRY_INTERVAL);
}

fn handle_incoming(
    incoming: Incoming,
    preferences: &DisplayPreferences,
    snapshot: &DisplaySnapshot,
) {
    let response = match &incoming.request {
        Ok(request) => handle_request(request, preferences, snapshot),
        Err(error) => Response::Result(CommandResult {
            success: false,
            reason: Some(error.clone()),
        }),
    };

    if let Err(error) = incoming.respond(&response) {
        log_error!("IPC response failed: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_changes_invalidate_the_running_lookup() {
        let (sender, receiver) = mpsc::channel();
        let mut state =
            PollState { info_load: InfoLoad::Loading, ..PollState::default() };
        request_display_info(&mut state, &sender);
        request_display_info(&mut state, &sender);
        assert!(state.info_load == InfoLoad::Obsolete);
        drop(sender);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn retries_missing_metadata_and_keeps_known_displays() {
        let mut snapshot =
            DisplaySnapshot { displays: vec![1, 2], info: HashMap::new() };
        let mut state = PollState::default();
        let info = DisplayInfo {
            name: "Monitor".into(),
            is_builtin: false,
            vendor_number: 1,
            model_number: 3,
            serial_number: 0,
        };
        apply_display_info(
            &mut snapshot,
            &mut state,
            Ok(HashMap::from([(1, info.clone())])),
        );
        assert!(state.info_retry_after.is_some());
        assert!(snapshot.info.contains_key(&1));
        apply_display_info(
            &mut snapshot,
            &mut state,
            Ok(HashMap::from([(2, info)])),
        );
        assert!(state.info_retry_after.is_none());
        assert_eq!(snapshot.info.len(), 2);
    }
}

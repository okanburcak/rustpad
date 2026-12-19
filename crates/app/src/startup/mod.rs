//! T085 startup orchestration: a short first-frame path with deferred
//! nonessential wiring and incrementally loaded session state.
//!
//! The normal launch payload is built in three steps:
//!
//! 1. Synchronously on the caller's stack: create the shell, install the
//!    syntax/language actions and syntax-highlighting toggle copied from core
//!    wiring, keep formatter commands (`pretty-print`, `minify`, `validate`)
//!    from the shell's default handlers, load the small recent-files list and
//!    attach the file-drop target. The caller then opens any startup paths and
//!    presents the window. Syntax and formatter commands therefore work on
//!    first use, before any deferred stage runs.
//! 2. At idle priority after the first frame is processed: install the rest of
//!    the core wiring (editing/selection controllers, theme controller, search
//!    dialog/results panel, folder workspace panel, file modes/watchers and the
//!    developer tools). Core wiring is idempotent for the first-frame actions.
//! 3. At idle priority after wiring: open the private session profile (lease,
//!    state store, journal writers) and on the next idle restore the workspace
//!    and recovery drafts, install session listeners, deduplicate startup
//!    paths against restored tabs and keep the startup tab active. Edits made
//!    in the window before restore are never discarded by the deduplication.
//!
//! The module also carries [`StartupProfile`], a small phase recorder used for
//! cold/warm launch measurements. Set `RUSTPAD_STARTUP_PROFILE=1` to print one
//! JSON line to stderr, or `RUSTPAD_STARTUP_PROFILE_OUT=<path>` to write it to
//! a file. The proposed cold-launch target is [`COLD_LAUNCH_TARGET_MS`].
//!
//! Integration point: `launch::main_window_at` delegates to
//! [`main_window_at`], and `launch::open_files` delegates to
//! [`open_files_window`], so the binary, self-test and session suites all use
//! this deferred startup path.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Instant;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use rustpad_settings::config::{self, LoadedSettings};

use crate::ports::{DocumentId, EditorEngine, StatusKind};
use crate::recents::Recents;
use crate::shell::{Shell, Tab};
use crate::wiring::performance::{install_performance_with, PerformancePolicy};

/// Proposed cold-launch target (first editable frame, process spawn to paint).
pub const COLD_LAUNCH_TARGET_MS: u64 = 500;

/// Set to a non-empty value other than `0` to print the startup profile JSON
/// line to stderr when the deferred startup completes.
pub const STARTUP_PROFILE_ENV: &str = "RUSTPAD_STARTUP_PROFILE";
/// Set to a filesystem path to write the startup profile JSON there when the
/// deferred startup completes (also enables profiling).
pub const STARTUP_PROFILE_OUT_ENV: &str = "RUSTPAD_STARTUP_PROFILE_OUT";

const MISSING_SESSION_ROOT: &str = "Session restore needs an absolute XDG_STATE_HOME or HOME. \
     Closing still asks before discarding edits.";

/// One recorded startup phase.
#[derive(Clone, Debug, PartialEq)]
pub struct StartupMark {
    /// Stable phase name (`shell_ready`, `wiring_ready`, `session_restored`, ...).
    pub name: &'static str,
    /// Milliseconds since the startup profile was created.
    pub elapsed_ms: f64,
    /// Milliseconds since the previous mark (or since profile creation).
    pub delta_ms: f64,
    /// Milliseconds since process creation when `/proc` is available.
    pub process_ms: Option<f64>,
}

/// Phase recorder for one launch window.
#[derive(Clone, Debug)]
pub struct StartupProfile {
    started: Instant,
    process_offset_ms: Option<f64>,
    marks: Vec<StartupMark>,
}

impl Default for StartupProfile {
    fn default() -> Self {
        Self::new()
    }
}

impl StartupProfile {
    pub fn new() -> Self {
        let started = Instant::now();
        let process_offset_ms = process_elapsed_ms();
        Self {
            started,
            process_offset_ms,
            marks: Vec::new(),
        }
    }

    /// Record a phase mark. Marks are kept in call order.
    pub fn mark(&mut self, name: &'static str) {
        let elapsed_ms = self.started.elapsed().as_secs_f64() * 1000.0;
        let delta_ms = self
            .marks
            .last()
            .map_or(elapsed_ms, |last| (elapsed_ms - last.elapsed_ms).max(0.0));
        let process_ms = self.process_offset_ms.map(|offset| offset + elapsed_ms);
        self.marks.push(StartupMark {
            name,
            elapsed_ms,
            delta_ms,
            process_ms,
        });
    }

    pub fn elapsed_ms(&self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1000.0
    }

    pub fn marks(&self) -> &[StartupMark] {
        &self.marks
    }

    pub fn find_mark(&self, name: &str) -> Option<&StartupMark> {
        self.marks.iter().find(|mark| mark.name == name)
    }

    /// Compare the first-frame (or, if absent, latest) mark against `target_ms`
    /// using the process-relative time when available and the in-process clock
    /// otherwise.
    pub fn meets_target(&self, target_ms: f64) -> Option<bool> {
        let mark = self
            .find_mark("first_frame")
            .or_else(|| self.marks.last())?;
        let elapsed = mark.process_ms.unwrap_or(mark.elapsed_ms);
        Some(elapsed <= target_ms)
    }

    /// Stable single-line JSON for benchmark records and logs.
    pub fn to_json(&self) -> String {
        let marks = self
            .marks
            .iter()
            .map(|mark| {
                let process = match mark.process_ms {
                    Some(value) => format!("{value:.3}"),
                    None => "null".to_owned(),
                };
                format!(
                    "{{\"name\":\"{}\",\"elapsed_ms\":{:.3},\"delta_ms\":{:.3},\"process_ms\":{}}}",
                    json_escape(mark.name),
                    mark.elapsed_ms,
                    mark.delta_ms,
                    process
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let meets = match self.meets_target(COLD_LAUNCH_TARGET_MS as f64) {
            Some(value) => value.to_string(),
            None => "null".to_owned(),
        };
        format!(
            "{{\"target_ms\":{},\"meets_target\":{},\"elapsed_ms\":{:.3},\"marks\":[{}]}}",
            COLD_LAUNCH_TARGET_MS,
            meets,
            self.elapsed_ms(),
            marks
        )
    }
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Milliseconds since this Linux process was created, from `/proc/self/stat`
/// field 22 and `/proc/uptime`. Returns `None` when the files are unavailable.
fn process_elapsed_ms() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let close = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // After ") ", field 3 (state) is index 0, so field 22 (starttime) is 19.
    let start_ticks: f64 = fields.get(19)?.parse().ok()?;
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let uptime_s: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    // Linux USER_HZ is 100 on supported Ubuntu architectures.
    let elapsed = uptime_s * 1000.0 - start_ticks * 10.0;
    Some(elapsed.max(0.0))
}

fn profile_requested() -> bool {
    std::env::var_os(STARTUP_PROFILE_ENV).is_some_and(|value| !value.is_empty() && value != "0")
}

fn emit_profile(profile: &StartupProfile) {
    let out = std::env::var_os(STARTUP_PROFILE_OUT_ENV).filter(|value| !value.is_empty());
    if out.is_none() && !profile_requested() {
        return;
    }
    let json = profile.to_json();
    if let Some(path) = out {
        let _ = std::fs::write(path, format!("{json}\n"));
    } else {
        eprintln!("RUSTPAD_STARTUP_PROFILE {json}");
    }
}

/// Observable progress of the deferred startup stages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StartupStatus {
    /// The shell and first-use syntax/formatter actions are ready to present.
    pub first_frame_ready: bool,
    /// The deferred core wiring (search, workspaces, file modes, tools) is installed.
    pub wiring_installed: bool,
    /// The session profile lease/store/journal open step has run.
    pub session_opened: bool,
    /// The session restore and listeners are complete.
    pub session_restored: bool,
    /// The window was destroyed before all deferred stages ran.
    pub cancelled: bool,
}

/// Handle for inspecting one startup's deferred progress and profile.
#[derive(Clone)]
pub struct StartupHandle {
    status: Rc<RefCell<StartupStatus>>,
    profile: Rc<RefCell<StartupProfile>>,
}

impl StartupHandle {
    pub fn status(&self) -> StartupStatus {
        *self.status.borrow()
    }

    pub fn is_complete(&self) -> bool {
        let status = self.status();
        status.wiring_installed && status.session_restored && !status.cancelled
    }

    pub fn is_cancelled(&self) -> bool {
        self.status.borrow().cancelled
    }

    pub fn profile(&self) -> StartupProfile {
        self.profile.borrow().clone()
    }

    /// Record a phase on this launch's profile (for example `files_opened` or
    /// `presented` from the launch caller).
    pub fn mark(&self, phase: &'static str) {
        self.profile.borrow_mut().mark(phase);
    }
}

/// Create the shell for a new window with only the first-frame work done, then
/// schedule deferred wiring and session restore on the GTK main context.
///
/// Used by `launch::main_window_at`. The caller keeps the shell alive (launch
/// calls `Shell::keep_alive`), opens startup files with `launch::open_into`
/// and calls `shell.present()`; the idle stages run after that call stack
/// returns and after the first frame is processed.
pub fn start_window_at(
    window: &gtk::Window,
    session_root: Option<&Path>,
) -> (Rc<Shell>, StartupHandle) {
    start_with_profile(window, session_root, UserProfile::Isolated(None))
}

enum UserProfile {
    Default,
    Isolated(Option<PathBuf>),
}

/// Start a window with isolated extension discovery and an optional settings
/// file. A missing settings path uses in-memory defaults.
pub fn start_window_at_with_settings(
    window: &gtk::Window,
    session_root: Option<&Path>,
    settings_path: Option<PathBuf>,
) -> (Rc<Shell>, StartupHandle) {
    start_with_profile(window, session_root, UserProfile::Isolated(settings_path))
}

fn start_with_profile(
    window: &gtk::Window,
    session_root: Option<&Path>,
    user_profile: UserProfile,
) -> (Rc<Shell>, StartupHandle) {
    let profile = Rc::new(RefCell::new(StartupProfile::new()));
    profile.borrow_mut().mark("start_window");

    let shell = Shell::new(window);
    crate::wiring::core::install_document_view_actions(&shell);
    profile.borrow_mut().mark("shell_ready");

    // Load once so the launch paths use the same policy as later Open requests.
    // Leave construction of the default worker pool and UI on the idle path.
    let settings = match &user_profile {
        UserProfile::Default => config::load_default(),
        UserProfile::Isolated(Some(path)) => config::load_from_path(path),
        UserProfile::Isolated(None) => LoadedSettings::fresh(),
    };
    let policy = PerformancePolicy::from_settings(&settings.settings().performance);
    if policy != PerformancePolicy::default() {
        install_performance_with(&shell, policy);
    }
    shell
        .tabs()
        .set_untitled_language(&settings.settings().editor.default_language);
    if let Some(tab) = shell.current() {
        shell.tabs().apply_untitled_language(&tab);
        crate::wiring::core::update_language_state(&shell, tab.engine().language());
    }

    // The recent-files list is a tiny bounded text file (at most ten records)
    // and loading never stats the listed files. Keeping it synchronous keeps
    // File > Open Recent and reopen-closed usable on the first frame.
    let recents = match session_root {
        Some(root) => {
            Recents::load(root.join(crate::recents::RECENT_FILE_NAME)).unwrap_or_default()
        }
        None => Recents::new(),
    };
    let recents = crate::recents::install_with(&shell, recents);
    shell.attach_recents(recents);
    profile.borrow_mut().mark("recents_ready");

    // Preserve the launch window's file-drop target; it is cheap to create and
    // must work before deferred wiring exists.
    let target = gtk::DropTarget::new(
        gtk::gdk::FileList::static_type(),
        gtk::gdk::DragAction::COPY,
    );
    let weak = Rc::downgrade(&shell);
    target.connect_drop(move |_, value, _, _| {
        let (Some(shell), Ok(list)) = (weak.upgrade(), value.get::<gtk::gdk::FileList>()) else {
            return false;
        };
        let _ = crate::launch::open_into(&shell, &list.files());
        true
    });
    shell.tabs().notebook().add_controller(target);

    let status = Rc::new(RefCell::new(StartupStatus {
        first_frame_ready: true,
        ..StartupStatus::default()
    }));
    let handle = StartupHandle {
        status: status.clone(),
        profile: profile.clone(),
    };
    profile.borrow_mut().mark("first_frame_ready");

    schedule_deferred_wiring(
        shell.clone(),
        session_root.map(Path::to_path_buf),
        matches!(user_profile, UserProfile::Default),
        settings,
        status,
        profile,
    );
    (shell, handle)
}

/// Drop-in replacement for `launch::main_window_at` that defers nonessential
/// wiring and incremental session loading until after the first frame.
pub fn main_window_at(window: &gtk::Window, session_root: Option<&Path>) -> Rc<Shell> {
    start_window_at(window, session_root).0
}

/// Create, populate and present a launch window (the real entry-point flow)
/// with deferred wiring/session loading.
pub fn open_files_window(
    app: &gtk::Application,
    files: &[gio::File],
    session_root: Option<&Path>,
) -> (gtk::Window, Rc<Shell>, StartupHandle) {
    let window = gtk::Window::builder().application(app).build();
    let (shell, handle) = start_with_profile(&window, session_root, UserProfile::Default);
    shell.keep_alive();

    // A close on the first frame still needs to record the open paths and
    // retain recovered tabs. Finish the deferred restore before retrying it.
    let startup = handle.clone();
    let close_queued = std::cell::Cell::new(false);
    window.connect_close_request(move |window| {
        if startup.is_complete() || startup.is_cancelled() {
            return glib::Propagation::Proceed;
        }
        if !close_queued.replace(true) {
            let startup = startup.clone();
            let window = window.downgrade();
            let _ = glib::timeout_add_local_full(
                std::time::Duration::from_millis(10),
                glib::Priority::DEFAULT_IDLE,
                move || {
                    let Some(window) = window.upgrade() else {
                        return glib::ControlFlow::Break;
                    };
                    if startup.is_cancelled() {
                        return glib::ControlFlow::Break;
                    }
                    if !startup.is_complete() {
                        return glib::ControlFlow::Continue;
                    }
                    window.close();
                    glib::ControlFlow::Break
                },
            );
        }
        glib::Propagation::Stop
    });

    let mut messages = shell.session_messages();
    if session_root.is_none()
        && !messages
            .iter()
            .any(|message| message == MISSING_SESSION_ROOT)
    {
        messages.push(MISSING_SESSION_ROOT.to_owned());
    }
    let failures = crate::launch::open_into(&shell, files);
    messages.extend(failures);
    if !messages.is_empty() {
        shell.set_session_messages(messages.clone());
        shell.show_status(StatusKind::Error, messages.join(" · "));
    }
    handle.mark("files_opened");
    shell.present();
    handle.mark("presented");
    (window, shell, handle)
}

// ---------------------------------------------------------------------------
// Deferred stages
// ---------------------------------------------------------------------------

fn schedule_deferred_wiring(
    shell: Rc<Shell>,
    session_root: Option<PathBuf>,
    discover_extensions: bool,
    settings: LoadedSettings,
    status: Rc<RefCell<StartupStatus>>,
    profile: Rc<RefCell<StartupProfile>>,
) {
    let weak = Rc::downgrade(&shell);
    drop(shell);
    // Idle priority (GTK redraw priority is higher) lets the mapped window's
    // first frame be processed before the heavier panels/actions are built.
    glib::idle_add_local_once(move || {
        let Some(shell) = live_shell(&weak) else {
            cancel_startup(&status, &profile);
            return;
        };
        profile.borrow_mut().mark("first_frame");
        crate::wiring::core::install_wiring(&shell);
        // v1.0 preferences and the optional extension host are part of the
        // normal launch path. Preferences load read-only and only write on a
        // deliberate Apply; the extension host discovers without enabling or
        // granting anything until an explicit user action.
        crate::wiring::preferences::install_with_loaded(&shell, settings);
        if discover_extensions {
            crate::extensions::install(&shell);
        } else {
            crate::extensions::install_with_config(
                &shell,
                rustpad_extensions::host::PluginHostConfig::new(),
            );
        }
        // A startup file was opened before the workspace panel existed. Apply
        // the same auto-follow the synchronous launch performs when no saved
        // workspace root overrides it during restore.
        if let Some(path) = shell.current().and_then(|tab| tab.path()) {
            if let Some(workspace) = shell.workspace() {
                workspace.follow_active_file(&path);
            }
        }
        status.borrow_mut().wiring_installed = true;
        profile.borrow_mut().mark("preferences_ready");
        profile.borrow_mut().mark("extensions_ready");
        profile.borrow_mut().mark("wiring_ready");
        schedule_session_open(&shell, session_root, status, profile);
    });
}

fn schedule_session_open(
    shell: &Rc<Shell>,
    session_root: Option<PathBuf>,
    status: Rc<RefCell<StartupStatus>>,
    profile: Rc<RefCell<StartupProfile>>,
) {
    let weak = Rc::downgrade(shell);
    glib::idle_add_local_once(move || {
        let Some(shell) = live_shell(&weak) else {
            cancel_startup(&status, &profile);
            return;
        };
        profile.borrow_mut().mark("session_open_start");
        let install_listeners = match session_root {
            Some(root) => {
                let (runtime, notices) = crate::session::open_at(&root);
                if let Some(runtime) = runtime {
                    shell.attach_session(runtime);
                }
                append_session_messages(&shell, notices);
                true
            }
            None => {
                append_session_messages(&shell, vec![MISSING_SESSION_ROOT.to_owned()]);
                false
            }
        };
        status.borrow_mut().session_opened = true;
        profile.borrow_mut().mark("session_opened");
        schedule_session_restore(&shell, status, profile, install_listeners);
    });
}

fn schedule_session_restore(
    shell: &Rc<Shell>,
    status: Rc<RefCell<StartupStatus>>,
    profile: Rc<RefCell<StartupProfile>>,
    install_listeners: bool,
) {
    let weak = Rc::downgrade(shell);
    glib::idle_add_local_once(move || {
        let Some(shell) = live_shell(&weak) else {
            cancel_startup(&status, &profile);
            return;
        };
        profile.borrow_mut().mark("session_restore_start");

        // The user may already be typing in Find or another panel while the
        // deferred session work runs. Preserve that widget's keyboard focus.
        let panel_focus = gtk::prelude::GtkWindowExt::focus(shell.window())
            .filter(|_| shell.current().is_some_and(|tab| !tab.has_editor_focus()));
        shell.set_restoring_with_panel_focus(panel_focus.is_some());

        // Startup paths (and any file the user already opened while the
        // deferred stages waited) are opened before restore. Remember them so
        // restored duplicates can be reconciled and the original active tab
        // kept after session state is applied.
        let pre_existing_tabs = shell.tabs().tabs();
        let pre_existing_ids: Vec<DocumentId> =
            pre_existing_tabs.iter().map(|tab| tab.id()).collect();
        let pre_existing: Vec<(DocumentId, PathBuf)> = pre_existing_tabs
            .into_iter()
            .filter_map(|tab| {
                shell
                    .open_or_pending_path(&tab)
                    .map(|path| (tab.id(), path))
            })
            .collect();
        let current_before = shell.current().map(|tab| tab.id());

        let notices = match shell.session() {
            Some(runtime) => crate::session::restore_from(&shell, &runtime),
            None => Vec::new(),
        };

        let preferred = deduplicate_restored_tabs(&shell, &pre_existing, current_before);
        ensure_unique_tab_keys(&shell, &pre_existing_ids);

        // Install the session listeners only after restore/deduplication so a
        // clean duplicate closed above is not reported as a user-closed file
        // or journaled as a draft. Without a usable profile root the shell
        // keeps the launch's original no-session behaviour.
        if install_listeners {
            crate::wiring::session::install_session_controller(&shell);
        }

        append_session_messages(&shell, notices);
        show_session_notices(&shell);

        if let Some(id) = preferred {
            if let Some(tab) = shell.tabs().tab(id) {
                shell.show_tab(&tab);
            }
        }
        shell.set_restoring_with_panel_focus(false);
        if let Some(widget) = panel_focus.filter(|widget| widget.is_mapped()) {
            let _ = widget.grab_focus();
        } else {
            shell.focus_editor();
        }
        if let Some(runtime) = shell.session() {
            if runtime.workspace_root().is_none() {
                if let Some(root) = shell.workspace_root() {
                    runtime.set_workspace_root(Some(root));
                }
            }
            // The first frame is already editable while restoration is queued.
            // Those edits could not reach the listeners that were installed
            // above, so queue them now using the reconciled tab keys.
            for tab in runtime.unprotected_tabs(shell.tabs()) {
                if pre_existing_ids.contains(&tab.id()) {
                    runtime.submit_journal(&tab);
                }
            }
            runtime.submit_state(shell.tabs());
        }

        {
            let mut state = status.borrow_mut();
            state.session_restored = true;
        }
        profile.borrow_mut().mark("session_restored");
        profile.borrow_mut().mark("complete");
        let finished = profile.borrow();
        emit_profile(&finished);
    });
}

fn live_shell(weak: &Weak<Shell>) -> Option<Rc<Shell>> {
    let shell = weak.upgrade()?;
    // GTK removes a closed window from this list immediately. A Rust
    // reference to the window can delay its destroy signal.
    let window: &gtk::Widget = shell.window().upcast_ref();
    gtk::Window::list_toplevels()
        .iter()
        .any(|candidate| candidate == window)
        .then_some(shell)
}

fn cancel_startup(status: &Rc<RefCell<StartupStatus>>, profile: &Rc<RefCell<StartupProfile>>) {
    status.borrow_mut().cancelled = true;
    let mut profile = profile.borrow_mut();
    if profile.find_mark("cancelled").is_none() {
        profile.mark("cancelled");
    }
}

fn append_session_messages(shell: &Shell, notices: Vec<String>) {
    let mut messages = shell.session_messages();
    for notice in notices {
        if !messages.contains(&notice) {
            messages.push(notice);
        }
    }
    shell.set_session_messages(messages);
}

fn show_session_notices(shell: &Shell) {
    let mut combined = shell.session_messages();
    if combined.is_empty() {
        return;
    }
    // A startup path error shown before the deferred restore must stay visible
    // when session notices arrive instead of being overwritten by them.
    if shell.status_label().has_css_class("error") {
        let prior = shell.status_label().text().to_string();
        if !prior.is_empty()
            && !combined
                .iter()
                .any(|message| message == &prior || prior.contains(message.as_str()))
        {
            combined.push(prior);
        }
    }
    shell.set_session_messages(combined);
    shell.show_session_messages();
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    matches!(
        (std::fs::canonicalize(left), std::fs::canonicalize(right)),
        (Ok(left), Ok(right)) if left == right
    )
}

/// The first-frame shell already allocated fresh tab keys while the session
/// was still closed. Restored tabs bring their saved keys, so keep the saved
/// keys on restored tabs and move any colliding pre-existing tab to a fresh
/// key. Draft ids are assigned only after this point, so the reassignment is
/// safe and keeps the persisted workspace state unique.
fn ensure_unique_tab_keys(shell: &Rc<Shell>, pre_existing: &[DocumentId]) {
    use std::collections::HashSet;

    let tabs = shell.tabs().tabs();
    for tab in &tabs {
        shell.tabs().reserve_key(tab.key());
    }

    let pre_existing: HashSet<_> = pre_existing.iter().copied().collect();
    let restored = tabs.iter().filter(|tab| !pre_existing.contains(&tab.id()));
    let initial = tabs.iter().filter(|tab| pre_existing.contains(&tab.id()));
    let mut keys = HashSet::new();
    for tab in restored.chain(initial) {
        if !keys.insert(tab.key()) {
            let fresh = shell.tabs().fresh_key();
            keys.insert(fresh);
            tab.set_key(fresh);
        }
    }
}

/// Reconcile tabs opened before session restore with restored tabs for the
/// same path. Clean startup tabs yield to the restored tab (which carries the
/// saved view/language/bookmarks); a tab with user edits or recovered content
/// is kept and a clean restored duplicate is closed. Returns the tab that
/// should remain active.
fn deduplicate_restored_tabs(
    shell: &Rc<Shell>,
    pre_existing: &[(DocumentId, PathBuf)],
    current: Option<DocumentId>,
) -> Option<DocumentId> {
    let mut preferred = current;
    for (id, path) in pre_existing {
        let Some(tab) = shell.tabs().tab(*id) else {
            continue;
        };
        let others: Vec<Rc<Tab>> = shell
            .tabs()
            .tabs()
            .into_iter()
            .filter(|other| other.id() != *id)
            .filter(|other| {
                other
                    .path()
                    .as_deref()
                    .is_some_and(|other_path| same_path(other_path, path))
            })
            .collect();
        if others.is_empty() {
            continue;
        }
        let protected = tab.is_dirty() || tab.is_recovered();
        if protected {
            for other in others {
                if !(other.is_dirty() || other.is_recovered()) {
                    if preferred == Some(other.id()) {
                        preferred = Some(*id);
                    }
                    shell.tabs().close(other.id());
                }
            }
        } else {
            let keep = others
                .iter()
                .find(|other| other.is_dirty() || other.is_recovered())
                .cloned()
                .unwrap_or_else(|| others[0].clone());
            if preferred == Some(*id) {
                preferred = Some(keep.id());
            }
            for other in others {
                if other.id() != keep.id() {
                    shell.tabs().close(other.id());
                }
            }
            shell.tabs().close(*id);
        }
    }
    preferred
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{gtk_thread, EditorEngine, Language};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "rustpad-t085-startup-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let context = gtk::glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn pump() {
        let context = gtk::glib::MainContext::default();
        for _ in 0..8 {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn save_workspace(profile: &Path, paths: &[&Path], active: usize) {
        let tabs: Vec<_> = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                rustpad_session::state::TabState::file(
                    rustpad_session::state::TabKey((index + 1) as u64),
                    *path,
                )
            })
            .collect();
        let state = rustpad_session::state::WorkspaceState {
            tabs,
            active: Some(rustpad_session::state::TabKey((active + 1) as u64)),
            ..rustpad_session::state::WorkspaceState::default()
        };
        rustpad_session::state::StateStore::open(profile)
            .unwrap()
            .save(&state)
            .unwrap();
    }

    #[test]
    fn configured_performance_routes_the_first_open_and_sets_worker_budgets() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("configured-performance");
            let settings = scratch.path("settings.toml");
            let path = scratch.path("rows.txt");
            fs::write(&path, "a row\n".repeat(32)).unwrap();
            fs::write(
                &settings,
                "[editor]\ndefault_language = \"rust\"\n[performance]\n\
                 large_file_threshold_bytes = 128\nsearch_max_file_bytes = 512\n\
                 window_bytes = 4096\nmax_workers = 2\nmax_pending_jobs = 8\n\
                 max_queued_bytes = 65536\n",
            )
            .unwrap();
            let window = gtk::Window::new();
            let (shell, startup) = start_window_at_with_settings(&window, None, Some(settings));
            assert_eq!(
                shell.current().unwrap().engine().language(),
                Some(Language::Rust)
            );
            assert_eq!(
                shell
                    .actions()
                    .action_state("set-language")
                    .and_then(|state| state.get::<String>()),
                Some("rust".to_owned())
            );
            let tab = shell.open_path_routed(&path, None).unwrap();
            assert!(tab.large_view().is_some(), "first open must use the viewer");
            shell.present();
            wait_until("deferred wiring", || startup.is_complete());
            let performance = shell.performance().unwrap();
            let policy = performance.policy();
            assert_eq!(policy.large_view_bytes, 128);
            assert_eq!(policy.async_open.large_view_bytes, 128);
            assert_eq!(policy.search_max_file_bytes, 512);
            assert_eq!(policy.window_bytes, 4096);
            assert_eq!(policy.job_budget.max_workers, 2);
            assert_eq!(policy.job_budget.max_pending_jobs, 8);
            assert_eq!(policy.job_budget.max_queued_bytes, 65_536);
            window.destroy();
            pump();
        });
    }

    #[test]
    fn t091_deferred_workspace_mount_keeps_the_startup_selection() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("startup-selection");
            let startup_path = scratch.path("İstanbul.txt");
            let text = "Selection made before the folder panel appears";
            fs::write(&startup_path, text).unwrap();
            let window = gtk::Window::new();
            let (shell, handle) = start_window_at(&window, Some(&scratch.path("profile")));
            crate::launch::open_into(&shell, &[gio::File::for_path(&startup_path)]);
            shell.present();

            let tab = shell.current().unwrap();
            assert!(tab.engine().view().is_realized());
            assert!(!handle.status().wiring_installed);
            let unrealized = Rc::new(std::cell::Cell::new(false));
            let watch = unrealized.clone();
            tab.engine()
                .view()
                .connect_unrealize(move |_| watch.set(true));
            tab.engine().select(0..text.len()).unwrap();
            wait_until("deferred startup completion", || handle.is_complete());

            assert!(shell.workspace().is_some());
            assert!(
                !unrealized.get(),
                "mounting the sidebar detached the active editor"
            );
            assert_eq!(tab.engine().selection(), Some(0..text.len()));
            assert_eq!(tab.engine().text(), text);
            assert!(tab.has_editor_focus());
            window.destroy();
        });
    }

    #[test]
    fn t091_session_restore_keeps_startup_find_input_focused() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("find-focus");
            let profile = scratch.path("profile");
            let startup_path = scratch.path("start.txt");
            let restored_path = scratch.path("restored.txt");
            let body = "before\nTICKET-017\nafter\n";
            fs::write(&startup_path, body).unwrap();
            fs::write(&restored_path, "restored body").unwrap();
            save_workspace(&profile, &[&restored_path], 0);

            let window = gtk::Window::new();
            let (shell, handle) = start_window_at(&window, Some(&profile));
            crate::launch::open_into(&shell, &[gio::File::for_path(&startup_path)]);
            shell.present();

            let context = glib::MainContext::default();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !handle.status().wiring_installed {
                assert!(Instant::now() < deadline, "search wiring did not install");
                if !context.iteration(false) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            assert!(!handle.status().session_restored);
            window.activate_action("win.find", None).unwrap();
            let wiring = shell.search().unwrap();
            let find = wiring.dialog();
            assert_eq!(find.focused_field(), crate::find_dialog::Field::Query);
            find.query_entry().set_text(r"TICKET-\d{3}");

            wait_until("session restore", || handle.is_complete());
            pump();
            assert_eq!(find.focused_field(), crate::find_dialog::Field::Query);
            assert_eq!(find.query_entry().text(), r"TICKET-\d{3}");
            assert_eq!(shell.current().unwrap().engine().text(), body);
            assert!(shell
                .tabs()
                .tabs()
                .iter()
                .any(|tab| tab.path().as_deref() == Some(restored_path.as_path())));
            find.hide();
            pump();
            assert!(shell.current().unwrap().has_editor_focus());
            window.destroy();
        });
    }

    #[test]
    fn t085_startup_defers_wiring_and_session_after_first_frame() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("deferred");
            let profile = scratch.path("profile");
            let startup_path = scratch.path("start.json");
            let restored_path = scratch.path("restored.txt");
            fs::write(&startup_path, r#"{"a":1}"#).unwrap();
            fs::write(&restored_path, "restored body").unwrap();
            save_workspace(&profile, &[&restored_path], 0);

            let window = gtk::Window::new();
            let (shell, handle) = start_window_at(&window, Some(&profile));

            // Before any idle stage runs, syntax and formatter commands must
            // exist and the heavy subsystems must not have been built yet.
            assert!(handle.status().first_frame_ready);
            assert!(!handle.is_complete());
            assert!(shell.search().is_none());
            assert!(shell.tools().is_none());
            assert!(shell.workspace().is_none());
            assert!(shell.file_modes().is_none());
            assert!(shell.theme_controller().is_none());
            assert!(shell.session().is_none());
            assert!(shell.actions().lookup_action("set-language").is_some());
            assert!(shell
                .actions()
                .lookup_action("syntax-highlighting")
                .is_some());
            assert!(shell.language_menu().n_items() >= 5);
            for action in ["pretty-print", "minify", "validate"] {
                assert!(shell.registry().spec(action).is_some(), "{action} spec");
                assert!(shell.registry().has_handler(action), "{action} handler");
            }

            // Open a path on startup and use the formatter and syntax toggle
            // before deferred wiring is installed.
            crate::launch::open_into(&shell, &[gio::File::for_path(&startup_path)]);
            shell.present();
            pump();

            // `pump` may have run the deferred stages; verify that the startup
            // file is open, the restored tab is present and startup wins focus.
            assert!(shell.search().is_some(), "deferred search wiring installed");
            assert!(shell.tools().is_some(), "deferred tools wiring installed");
            assert!(shell.workspace().is_some(), "deferred workspace installed");
            assert!(
                shell.file_modes().is_some(),
                "deferred file modes installed"
            );
            assert!(
                shell.theme_controller().is_some(),
                "deferred theme installed"
            );
            assert!(shell.session().is_some(), "session opened");
            assert!(
                shell.session_controller().is_some(),
                "session listeners installed"
            );
            wait_until("startup complete", || handle.is_complete());
            let status = handle.status();
            assert!(status.wiring_installed);
            assert!(status.session_opened);
            assert!(status.session_restored);
            assert!(!status.cancelled);

            let startup_tab = shell
                .tabs()
                .tabs()
                .into_iter()
                .find(|tab| tab.path().as_deref() == Some(startup_path.as_path()))
                .expect("startup path opened");
            assert_eq!(startup_tab.engine().text(), r#"{"a":1}"#);
            assert_eq!(shell.current().map(|tab| tab.id()), Some(startup_tab.id()));
            assert_eq!(
                startup_tab.engine().language(),
                Some(Language::Json),
                "startup language detected on first frame"
            );

            let restored = shell
                .tabs()
                .tabs()
                .into_iter()
                .find(|tab| tab.path().as_deref() == Some(restored_path.as_path()))
                .expect("session tab restored");
            assert_eq!(restored.engine().text(), "restored body");
            let mut keys: Vec<_> = shell.tabs().tabs().iter().map(|tab| tab.key()).collect();
            keys.sort_by_key(|key| key.0);
            keys.dedup();
            assert_eq!(
                keys.len(),
                shell.tabs().tabs().len(),
                "restored and pre-existing tabs must keep unique session keys"
            );

            // Formatter and syntax toggle still work after deferred wiring.
            window.activate_action("win.pretty-print", None).unwrap();
            assert_eq!(startup_tab.engine().text(), "{\n  \"a\": 1\n}");
            window
                .activate_action("win.syntax-highlighting", None)
                .unwrap();
            assert_eq!(
                shell
                    .actions()
                    .action_state("syntax-highlighting")
                    .and_then(|state| state.get::<bool>()),
                Some(false)
            );
            window
                .activate_action("win.set-language", Some(&"xml".to_variant()))
                .unwrap();
            assert_eq!(startup_tab.engine().language(), Some(Language::Xml));

            let profile = handle.profile();
            for phase in [
                "start_window",
                "shell_ready",
                "recents_ready",
                "first_frame_ready",
                "first_frame",
                "wiring_ready",
                "session_opened",
                "session_restored",
                "complete",
            ] {
                assert!(
                    profile.find_mark(phase).is_some(),
                    "missing profile mark {phase}"
                );
            }
            let marks = profile.marks();
            for pair in marks.windows(2) {
                assert!(pair[1].elapsed_ms >= pair[0].elapsed_ms - 0.001);
                assert!(pair[1].delta_ms >= 0.0);
            }

            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t085_startup_formatter_and_syntax_work_before_deferred_stage() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("first-use");
            let path = scratch.path("first.json");
            fs::write(&path, r#"{"k":[1,2]}"#).unwrap();

            let window = gtk::Window::new();
            let (shell, handle) = start_window_at(&window, None);
            assert!(!handle.status().wiring_installed);
            assert!(shell.search().is_none(), "deferred wiring has not run");
            window.present();

            crate::launch::open_into(&shell, &[gio::File::for_path(&path)]);
            let tab = shell.current().unwrap();
            assert_eq!(tab.engine().language(), Some(Language::Json));

            // Formatter command works immediately, before idle wiring.
            assert!(shell.registry().dispatch("pretty-print"));
            assert_eq!(tab.engine().text(), "{\n  \"k\": [\n    1,\n    2\n  ]\n}");
            assert!(shell.status_label().text().contains("formatted"));

            // Syntax toggle works immediately and off/on updates the buffer.
            window
                .activate_action("win.syntax-highlighting", None)
                .unwrap();
            assert_eq!(
                shell
                    .actions()
                    .action_state("syntax-highlighting")
                    .and_then(|state| state.get::<bool>()),
                Some(false)
            );
            window
                .activate_action("win.syntax-highlighting", None)
                .unwrap();
            assert_eq!(
                shell
                    .actions()
                    .action_state("syntax-highlighting")
                    .and_then(|state| state.get::<bool>()),
                Some(true)
            );
            assert_eq!(tab.engine().language(), Some(Language::Json));

            // Let deferred stages finish and confirm the actions still work.
            window.present();
            wait_until("complete", || handle.is_complete());
            assert!(shell.actions().lookup_action("set-language").is_some());
            assert!(shell
                .actions()
                .lookup_action("syntax-highlighting")
                .is_some());
            assert_eq!(
                shell
                    .actions()
                    .action_state("syntax-highlighting")
                    .and_then(|state| state.get::<bool>()),
                Some(true)
            );
            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t085_startup_path_deduplicates_with_restored_session_and_keeps_edits() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("dedupe");
            let profile = scratch.path("profile");
            let shared = scratch.path("shared.txt");
            let other = scratch.path("other.txt");
            fs::write(&shared, "shared original\n").unwrap();
            fs::write(&other, "other body\n").unwrap();
            save_workspace(&profile, &[&shared, &other], 1);

            let window = gtk::Window::new();
            let (shell, handle) = start_window_at(&window, Some(&profile));

            crate::launch::open_into(&shell, &[gio::File::for_path(&shared)]);
            let startup_tab = shell.current().unwrap();
            assert_eq!(startup_tab.path().as_deref(), Some(shared.as_path()));
            // User edits during the small deferred window must never be lost
            // when session restore opens the same path from disk.
            let buffer = startup_tab.engine().buffer();
            buffer.insert(&mut buffer.end_iter(), "unsaved while restoring");
            buffer.set_modified(true);
            assert!(startup_tab.is_dirty());

            shell.present();
            wait_until("complete", || handle.is_complete());

            let shared_tabs: Vec<_> = shell
                .tabs()
                .tabs()
                .into_iter()
                .filter(|tab| tab.path().as_deref() == Some(shared.as_path()))
                .collect();
            assert_eq!(
                shared_tabs.len(),
                1,
                "startup path must not duplicate a restored session tab"
            );
            assert_eq!(shared_tabs[0].id(), startup_tab.id());
            assert_eq!(
                shared_tabs[0].engine().text(),
                "shared original\nunsaved while restoring"
            );
            assert!(shared_tabs[0].is_dirty());
            assert_eq!(shell.current().map(|tab| tab.id()), Some(startup_tab.id()));

            let restored_other = shell
                .tabs()
                .tabs()
                .into_iter()
                .find(|tab| tab.path().as_deref() == Some(other.as_path()))
                .expect("unrelated restored tab kept");
            assert_eq!(restored_other.engine().text(), "other body\n");
            assert_eq!(restored_other.key(), rustpad_session::state::TabKey(2));

            // An edit made before the listeners exist must reach recovery
            // without a second edit or a graceful quit.
            let session = shell.session().expect("startup opened a session");
            let draft_id = startup_tab.draft_id().expect("first-frame edit was queued");
            wait_until("first-frame edit saved in the recovery journal", || {
                session
                    .journal()
                    .recover()
                    .unwrap()
                    .draft(draft_id)
                    .is_some_and(|draft| {
                        draft.snapshot.text == "shared original\nunsaved while restoring"
                    })
            });
            assert_eq!(fs::read_to_string(&shared).unwrap(), "shared original\n");

            // The corrected tab set and active tab are what the session persists.
            let captured = crate::session::capture_workspace(shell.tabs());
            assert_eq!(captured.tabs.len(), 2);
            assert_eq!(
                captured.active,
                Some(captured.tab(startup_tab.key()).unwrap().key)
            );

            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t085_startup_clean_path_keeps_restored_tab_and_active() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("clean-dedupe");
            let profile = scratch.path("profile");
            let shared = scratch.path("shared.txt");
            let other = scratch.path("other.txt");
            fs::write(&shared, "shared body\n").unwrap();
            fs::write(&other, "other body\n").unwrap();
            save_workspace(&profile, &[&shared, &other], 1);

            let window = gtk::Window::new();
            let (shell, handle) = start_window_at(&window, Some(&profile));
            crate::launch::open_into(&shell, &[gio::File::for_path(&shared)]);
            let startup_id = shell.current().unwrap().id();
            shell.present();
            wait_until("complete", || handle.is_complete());

            let shared_tabs: Vec<_> = shell
                .tabs()
                .tabs()
                .into_iter()
                .filter(|tab| tab.path().as_deref() == Some(shared.as_path()))
                .collect();
            assert_eq!(shared_tabs.len(), 1, "one tab for the shared startup path");
            assert_eq!(shared_tabs[0].engine().text(), "shared body\n");
            assert_eq!(shared_tabs[0].key(), rustpad_session::state::TabKey(1));
            assert_eq!(
                shell.current().map(|tab| tab.id()),
                Some(shared_tabs[0].id()),
                "startup path stays the active tab after restore"
            );
            // The restored tab (with its session key) is preferred over the
            // clean first-frame placeholder tab.
            assert_ne!(
                shared_tabs[0].id(),
                startup_id,
                "clean startup tab yields to the restored session tab"
            );
            assert!(shell
                .tabs()
                .tabs()
                .iter()
                .any(|tab| tab.path().as_deref() == Some(other.as_path())));
            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t085_startup_missing_path_reports_error_and_still_restores() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("missing");
            let profile = scratch.path("profile");
            let restored_path = scratch.path("restored.txt");
            let good_path = scratch.path("good.txt");
            let missing_path = scratch.path("missing.txt");
            fs::write(&restored_path, "restored").unwrap();
            fs::write(&good_path, "good").unwrap();
            save_workspace(&profile, &[&restored_path], 0);

            let window = gtk::Window::new();
            let (shell, handle) = start_window_at(&window, Some(&profile));
            crate::launch::open_into(
                &shell,
                &[
                    gio::File::for_path(&missing_path),
                    gio::File::for_path(&good_path),
                ],
            );
            shell.present();
            wait_until("complete", || handle.is_complete());

            assert!(
                shell.status_label().text().contains("Could not open"),
                "startup failure must stay visible, got: {}",
                shell.status_label().text()
            );
            assert!(shell
                .tabs()
                .tabs()
                .iter()
                .any(|tab| tab.path().as_deref() == Some(good_path.as_path())));
            assert!(shell
                .tabs()
                .tabs()
                .iter()
                .any(|tab| tab.path().as_deref() == Some(restored_path.as_path())));
            assert_eq!(shell.current().and_then(|tab| tab.path()), Some(good_path));
            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t085_startup_locked_profile_reports_notice_and_keeps_startup_file() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("locked");
            let profile = scratch.path("profile");
            let held = crate::session::acquire_lock(&profile)
                .unwrap()
                .expect("first instance holds the profile lease");
            let startup_path = scratch.path("start.txt");
            fs::write(&startup_path, "startup content").unwrap();

            let window = gtk::Window::new();
            let (shell, handle) = start_window_at(&window, Some(&profile));
            crate::launch::open_into(&shell, &[gio::File::for_path(&startup_path)]);
            shell.present();
            wait_until("complete", || handle.is_complete());

            assert!(
                shell.session().is_none(),
                "locked profile must not attach a runtime"
            );
            assert!(shell.session_controller().is_some());
            assert!(
                shell
                    .status_label()
                    .text()
                    .contains("Another RustPad instance"),
                "profile notice must be visible, got: {}",
                shell.status_label().text()
            );
            let tab = shell
                .tabs()
                .tabs()
                .into_iter()
                .find(|tab| tab.path().as_deref() == Some(startup_path.as_path()))
                .expect("startup file stays open");
            assert_eq!(tab.engine().text(), "startup content");
            assert_eq!(shell.current().map(|tab| tab.id()), Some(tab.id()));
            drop(held);
            window.destroy();
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t085_startup_window_closed_before_deferred_stages_cancels_cleanly() {
        gtk_thread::run(|| {
            let scratch = Scratch::new("cancel");
            let profile = scratch.path("profile");
            let window = gtk::Window::new();
            let (shell, handle) = start_window_at(&window, Some(&profile));
            assert!(!handle.is_complete());
            // Destroy before any deferred idle callback can run.
            window.destroy();
            pump();
            wait_until("cancellation recorded", || handle.is_cancelled());
            assert!(!handle.is_complete());
            assert!(handle.status().cancelled);
            assert!(
                handle.profile().find_mark("cancelled").is_some(),
                "cancellation is profiled"
            );
            drop(shell);
            drop(window);
        });
    }

    #[test]
    fn t085_startup_profile_records_phases_and_target_shape() {
        let mut profile = StartupProfile::new();
        profile.mark("shell_ready");
        profile.mark("first_frame");
        profile.mark("wiring_ready");
        profile.mark("complete");
        let marks = profile.marks();
        assert_eq!(marks.len(), 4);
        assert_eq!(marks[0].name, "shell_ready");
        for pair in marks.windows(2) {
            assert!(pair[1].elapsed_ms >= pair[0].elapsed_ms);
            assert!(pair[1].delta_ms >= 0.0);
            assert_eq!(pair[1].process_ms.is_some(), pair[0].process_ms.is_some());
        }
        let json = profile.to_json();
        assert!(json.contains("\"target_ms\":500"), "{json}");
        assert!(json.contains("\"name\":\"first_frame\""), "{json}");
        assert!(json.contains("\"meets_target\":"), "{json}");
        assert_eq!(COLD_LAUNCH_TARGET_MS, 500);
        // The target check uses the first_frame mark when present.
        let first = profile.find_mark("first_frame").unwrap();
        let expected = first.process_ms.unwrap_or(first.elapsed_ms) <= 500.0;
        assert_eq!(profile.meets_target(500.0), Some(expected));
        assert_eq!(profile.meets_target(-1.0), Some(false));
    }
}

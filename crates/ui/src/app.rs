//! Desktop UI application controller uniting the on-demand WebView2 window,
//! native Windows system tray icon, library scanner, persistent settings, and
//! [`WallpaperSupervisor`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use frame_desktop_host::{
    SystemTrayIcon, TrayCommand, enable_per_monitor_dpi_awareness, enumerate_monitors,
    trim_process_working_set,
};
use frame_scene::{AppSettings, normalize_wallpaper_key, scan_wallpaper_library};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{
    DragDropEvent, MemoryUsageLevel, Rect, Theme, WebContext, WebView, WebViewBuilder,
    WebViewBuilderExtWindows, WebViewExtWindows,
};

use crate::catalog::{install_catalog_wallpaper, list_free_catalog};
use crate::hotkeys::{GlobalHotkeys, HotkeyAction};
use crate::instance::SingleInstanceGuard;
use crate::ipc::{
    UiRequest, UiSettingsDto, UiStateSnapshot, UiToast, UiWallpaperItem, build_library_items,
    build_monitor_items, is_managed_deletable_path, resolve_existing_dir,
};
use crate::protocol::{
    PreviewRegistry, TRAY_LOGO_PNG, UI_ENTRY_URL, UI_PROTOCOL_SCHEME, serve_ui_request,
};
use crate::sources::{
    ExternalDownloadProgress, ExternalSourcePageResult, download_external_wallpaper_with_progress,
    fetch_external_source_page,
};
use crate::supervisor::WallpaperSupervisor;
use crate::updater::{
    CURRENT_VERSION, UpdateCheckResult, UpdateDownloadProgress, check_for_updates,
    download_msi_with_progress, launch_detached_msi_upgrade,
};
use crate::window::{
    UiWindow, WindowSyncEvent, WindowsAccentPalette, pick_folder_dialog,
    pick_wallpaper_file_dialog, read_windows_accent_palette, wait_for_ui_messages_or_event,
};
use crate::workshop::{
    WorkshopFolderWatcher, WorkshopPageResult, detect_workshop_dir, fetch_workshop_page,
    open_external_uri, open_in_browser, open_in_steam_client,
};

/// Startup configuration for [`UiApp`].
#[derive(Debug, Clone)]
pub struct UiAppConfig {
    /// Start hidden in the system tray without creating the WebView2 UI window yet.
    pub start_minimized: bool,
    /// Enable WebView2 DevTools (`F12`) for UI debugging.
    pub devtools: bool,
    /// Auto-resume the saved default wallpaper from `settings.json` on startup.
    pub auto_resume: bool,
    /// Optional time limit in seconds (useful for automated smoke tests).
    pub max_seconds: Option<u64>,
    /// Override path for `settings.json` (defaults to `%APPDATA%\frame-rust\settings.json`).
    pub config_path: Option<PathBuf>,
}

impl Default for UiAppConfig {
    fn default() -> Self {
        Self {
            start_minimized: false,
            devtools: false,
            auto_resume: true,
            max_seconds: None,
            config_path: None,
        }
    }
}

/// RAII STA COM apartment guard required by WebView2 on the UI thread.
struct ComApartmentGuard {
    uninit: bool,
}

impl ComApartmentGuard {
    fn init_sta() -> Self {
        // SAFETY: Initializing single-threaded COM apartment on the UI thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        Self { uninit: hr.is_ok() }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.uninit {
            // SAFETY: Matches successful `CoInitializeEx` on this same thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Active WebView2 UI window session.
///
/// Field drop order is critical: `webview` MUST drop before `_web_context` and `window` so
/// WebView2 detaches cleanly before the parent Win32 HWND is destroyed. Dropping `UiSession`
/// frees 100% of UI browser memory while the tray icon and live wallpaper worker remain running.
struct UiSession {
    webview: Rc<WebView>,
    _web_context: WebContext,
    window: UiWindow,
    webview_visible: bool,
    last_bounds: (u32, u32),
    opened_at: Instant,
    did_initial_trim: bool,
    drag_active: Arc<AtomicBool>,
    drag_dirty: Arc<AtomicBool>,
}

fn ui_webview_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("frame-rust").join("webview-ui")
}

impl Drop for UiSession {
    fn drop(&mut self) {
        // Release the `Rc<WebView>` clone held by `window` before `self.webview` drops.
        self.window.clear_live_resize_handler();
    }
}

impl UiSession {
    fn open(
        previews: PreviewRegistry,
        ipc_inbox: Arc<Mutex<Vec<UiRequest>>>,
        devtools: bool,
    ) -> Result<Self, String> {
        let window = UiWindow::new(concat!("frame-rust ", env!("CARGO_PKG_VERSION")), 1360, 860)?;
        let (w, h) = window.client_size();
        let bounds = Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(w, h).into(),
        };

        let data_dir = ui_webview_data_dir();
        let _ = std::fs::create_dir_all(&data_dir);
        let mut web_context = WebContext::new(Some(data_dir));

        let ui_browser_args = "\
            --disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,Translate,OptimizationHints,MediaRouter,BackForwardCache,Prerender2,PaintHolding,SpareRendererForSitePerProcess,LensOverlay,msEdgeSidebarV2,msEdgeMiniMenu,msEdgeWorkspaces,msEdgeShopping \
            --no-first-run \
            --no-default-browser-check \
            --disable-domain-reliability \
            --disable-client-side-phishing-detection \
            --disable-breakpad \
            --disable-background-networking \
            --disable-component-update \
            --disable-sync \
            --disable-default-apps \
            --disable-extensions \
            --disable-speech-api \
            --renderer-process-limit=1 \
            --num-raster-threads=1 \
            --disable-checker-imaging \
            --default-tile-width=256 \
            --default-tile-height=256 \
            --max-tiles-for-interest-area=16 \
            --js-flags=--max-old-space-size=128,--optimize-for-size \
            --force-gpu-mem-available-mb=64 \
            --disk-cache-size=16777216";

        let drag_active = Arc::new(AtomicBool::new(false));
        let drag_dirty = Arc::new(AtomicBool::new(false));
        let drag_active_cb = Arc::clone(&drag_active);
        let drag_dirty_cb = Arc::clone(&drag_dirty);
        let ipc_for_drop = Arc::clone(&ipc_inbox);

        let webview = WebViewBuilder::new_with_web_context(&mut web_context)
            .with_bounds(bounds)
            .with_background_color((28, 31, 36, 255))
            .with_devtools(devtools)
            .with_default_context_menus(devtools)
            .with_browser_accelerator_keys(devtools)
            .with_theme(Theme::Dark)
            .with_https_scheme(true)
            .with_additional_browser_args(ui_browser_args)
            .with_custom_protocol(UI_PROTOCOL_SCHEME.to_string(), move |_id, req| {
                serve_ui_request(&previews, &req)
            })
            .with_drag_drop_handler(move |ev| {
                match ev {
                    DragDropEvent::Enter { .. } => {
                        drag_active_cb.store(true, Ordering::Release);
                        drag_dirty_cb.store(true, Ordering::Release);
                    }
                    DragDropEvent::Leave => {
                        drag_active_cb.store(false, Ordering::Release);
                        drag_dirty_cb.store(true, Ordering::Release);
                    }
                    DragDropEvent::Drop { paths, .. } => {
                        drag_active_cb.store(false, Ordering::Release);
                        drag_dirty_cb.store(true, Ordering::Release);
                        let str_paths: Vec<String> = paths
                            .into_iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect();
                        if !str_paths.is_empty()
                            && let Ok(mut guard) = ipc_for_drop.lock()
                        {
                            guard.push(UiRequest::ImportDroppedPaths { paths: str_paths });
                        }
                    }
                    _ => {}
                }
                true
            })
            .with_ipc_handler(
                move |req| match serde_json::from_str::<UiRequest>(req.body()) {
                    Ok(parsed) => {
                        if let Ok(mut guard) = ipc_inbox.lock() {
                            guard.push(parsed);
                        }
                    }
                    Err(err) => {
                        tracing::warn!("ignoring malformed UI IPC payload: {err}");
                    }
                },
            )
            .with_url(UI_ENTRY_URL)
            .build_as_child(&window)
            .map_err(|e| format!("failed to initialize WebView2 UI: {e}"))?;

        let webview = Rc::new(webview);
        let wv_resize = Rc::clone(&webview);
        window.set_live_resize_handler(Box::new(move |rw, rh| {
            let b = Rect {
                position: PhysicalPosition::new(0, 0).into(),
                size: PhysicalSize::new(rw.max(1), rh.max(1)).into(),
            };
            let _ = wv_resize.set_bounds(b);
        }));

        Ok(Self {
            webview,
            _web_context: web_context,
            window,
            webview_visible: true,
            last_bounds: (w, h),
            opened_at: Instant::now(),
            did_initial_trim: false,
            drag_active,
            drag_dirty,
        })
    }

    fn reconcile_window_state(&mut self) {
        if !self.did_initial_trim && self.opened_at.elapsed() >= Duration::from_secs(3) {
            self.did_initial_trim = true;
            frame_desktop_host::trim_webview_children_working_sets();
        }
        match self.window.current_sync_state() {
            WindowSyncEvent::Minimized => {
                if self.webview_visible {
                    let _ = self.webview.set_visible(false);
                    let _ = self.webview.set_memory_usage_level(MemoryUsageLevel::Low);
                    frame_desktop_host::trim_webview_children_working_sets();
                    self.webview_visible = false;
                }
            }
            WindowSyncEvent::VisibleSized(width, height) => {
                let became_visible = !self.webview_visible;
                let size_changed = self.last_bounds != (width, height);
                if became_visible {
                    let _ = self
                        .webview
                        .set_memory_usage_level(MemoryUsageLevel::Normal);
                    let _ = self.webview.set_visible(true);
                    self.webview_visible = true;
                }
                if became_visible || size_changed {
                    let bounds = Rect {
                        position: PhysicalPosition::new(0, 0).into(),
                        size: PhysicalSize::new(width.max(1), height.max(1)).into(),
                    };
                    let _ = self.webview.set_bounds(bounds);
                    self.last_bounds = (width, height);
                }
            }
        }
    }

    fn push_state(&self, snapshot: &UiStateSnapshot) {
        let Ok(json) = serde_json::to_string(snapshot) else {
            return;
        };
        let script = format!("window.__frameReceiveState && window.__frameReceiveState({json});");
        let _ = self.webview.evaluate_script(&script);
    }

    fn push_status_only(&self, status: &crate::supervisor::SupervisorStatus) {
        let Ok(json) = serde_json::to_string(status) else {
            return;
        };
        let script = format!("window.__frameReceiveStatus && window.__frameReceiveStatus({json});");
        let _ = self.webview.evaluate_script(&script);
    }

    fn push_workshop_page(&self, page: &WorkshopPageResult) {
        let Ok(json) = serde_json::to_string(page) else {
            return;
        };
        let script =
            format!("window.__frameReceiveWorkshop && window.__frameReceiveWorkshop({json});");
        let _ = self.webview.evaluate_script(&script);
    }

    fn push_external_page(&self, page: &ExternalSourcePageResult) {
        let Ok(json) = serde_json::to_string(page) else {
            return;
        };
        let script =
            format!("window.__frameReceiveExternal && window.__frameReceiveExternal({json});");
        let _ = self.webview.evaluate_script(&script);
    }

    fn push_external_download_progress(&self, progress: &ExternalDownloadProgress) {
        let Ok(json) = serde_json::to_string(progress) else {
            return;
        };
        let script = format!(
            "window.__frameExternalDownloadProgress && window.__frameExternalDownloadProgress({json});"
        );
        let _ = self.webview.evaluate_script(&script);
    }

    fn push_external_download_done(&self, id: &str, ok: bool) {
        let Ok(id_json) = serde_json::to_string(id) else {
            return;
        };
        let script = format!(
            "window.__frameExternalDownloadDone && window.__frameExternalDownloadDone({id_json}, {ok});"
        );
        let _ = self.webview.evaluate_script(&script);
    }

    fn flush_drag_indicator(&self) {
        if self.drag_dirty.swap(false, Ordering::AcqRel) {
            let active = self.drag_active.load(Ordering::Acquire);
            let script = format!("window.__frameDragState && window.__frameDragState({active});");
            let _ = self.webview.evaluate_script(&script);
        }
    }

    fn push_update_progress(&self, progress: &UpdateDownloadProgress) {
        let Ok(json) = serde_json::to_string(progress) else {
            return;
        };
        let script =
            format!("window.__frameUpdateProgress && window.__frameUpdateProgress({json});");
        let _ = self.webview.evaluate_script(&script);
    }
}

struct ExternalDownloadOutcome {
    id: String,
    title: String,
    apply: bool,
    result: Result<PathBuf, String>,
}

/// Top-level `frame-ui` desktop manager controller.
pub struct UiApp {
    config: UiAppConfig,
    config_path: PathBuf,
    settings: AppSettings,
    library: Vec<UiWallpaperItem>,
    scanned_roots: Vec<String>,
    previews: PreviewRegistry,
    supervisor: WallpaperSupervisor,
    tray: Option<SystemTrayIcon>,
    hotkeys: Option<GlobalHotkeys>,
    playlist_cursor: usize,
    session: Option<UiSession>,
    ipc_inbox: Arc<Mutex<Vec<UiRequest>>>,
    workshop_tx: Sender<WorkshopPageResult>,
    workshop_rx: Receiver<WorkshopPageResult>,
    external_tx: Sender<ExternalSourcePageResult>,
    external_rx: Receiver<ExternalSourcePageResult>,
    external_dl_prog_tx: Sender<ExternalDownloadProgress>,
    external_dl_prog_rx: Receiver<ExternalDownloadProgress>,
    external_dl_tx: Sender<ExternalDownloadOutcome>,
    external_dl_rx: Receiver<ExternalDownloadOutcome>,
    active_external_downloads: usize,
    update_tx: Sender<UpdateCheckResult>,
    update_rx: Receiver<UpdateCheckResult>,
    update_progress_tx: Sender<UpdateDownloadProgress>,
    update_progress_rx: Receiver<UpdateDownloadProgress>,
    install_update_tx: Sender<Result<PathBuf, String>>,
    install_update_rx: Receiver<Result<PathBuf, String>>,
    update_download_in_flight: bool,
    pending_update_msi: Option<PathBuf>,
    latest_update: Option<UpdateCheckResult>,
    we_installed: bool,
    watcher: WorkshopFolderWatcher,
    accent: WindowsAccentPalette,
    single_instance: Option<SingleInstanceGuard>,
    pending_auto_resume: Option<(u8, Instant)>,
    auto_resume_retries_used: u8,
    running: bool,
    // Dropped last so STA COM remains initialized until WebView2 and Win32 windows are torn down.
    _com: ComApartmentGuard,
}

impl UiApp {
    /// Initializes persistent settings, scans the wallpaper library, registers the system tray,
    /// and optionally opens the UI window and resumes the saved wallpaper.
    pub fn start(config: UiAppConfig) -> Result<Self, String> {
        let _ = enable_per_monitor_dpi_awareness();
        let com = ComApartmentGuard::init_sta();
        let config_path = config
            .config_path
            .clone()
            .unwrap_or_else(AppSettings::default_path);
        let mut settings = AppSettings::load_or_default(&config_path)?;
        // Sync displayed auto-start toggle with live HKCU Run registry state (read-only).
        settings.start_with_windows = crate::autostart::is_autostart_enabled();
        let previews = PreviewRegistry::default();
        let supervisor = WallpaperSupervisor::new();
        let tray = SystemTrayIcon::new_with_ui_and_icon("frame-rust", Some(TRAY_LOGO_PNG)).ok();
        let ipc_inbox = Arc::new(Mutex::new(Vec::new()));
        let (workshop_tx, workshop_rx) = mpsc::channel();
        let (external_tx, external_rx) = mpsc::channel();
        let (external_dl_prog_tx, external_dl_prog_rx) = mpsc::channel();
        let (external_dl_tx, external_dl_rx) = mpsc::channel();
        let (update_tx, update_rx) = mpsc::channel();
        let (update_progress_tx, update_progress_rx) = mpsc::channel();
        let (install_update_tx, install_update_rx) = mpsc::channel();
        let ws_dir = detect_workshop_dir(settings.we_assets_override.as_deref());
        let we_installed = ws_dir.is_some()
            || frame_scene::resolve_we_assets_dir(settings.we_assets_override.as_deref()).is_some();
        let watcher = WorkshopFolderWatcher::new(ws_dir);
        let accent = read_windows_accent_palette();

        let auto_check_updates = settings.check_for_updates && config.max_seconds.is_none();

        let hotkeys = if settings.global_hotkeys_enabled {
            GlobalHotkeys::register_default().ok()
        } else {
            None
        };

        let mut app = Self {
            config,
            config_path,
            settings,
            library: Vec::new(),
            scanned_roots: Vec::new(),
            previews,
            supervisor,
            tray,
            hotkeys,
            playlist_cursor: 0,
            session: None,
            ipc_inbox,
            workshop_tx,
            workshop_rx,
            external_tx,
            external_rx,
            external_dl_prog_tx,
            external_dl_prog_rx,
            external_dl_tx,
            external_dl_rx,
            active_external_downloads: 0,
            update_tx,
            update_rx,
            update_progress_tx,
            update_progress_rx,
            install_update_tx,
            install_update_rx,
            update_download_in_flight: false,
            pending_update_msi: None,
            latest_update: None,
            we_installed,
            watcher,
            accent,
            single_instance: None,
            pending_auto_resume: None,
            auto_resume_retries_used: 0,
            running: true,
            _com: com,
        };

        if auto_check_updates {
            let tx = app.update_tx.clone();
            std::thread::spawn(move || {
                let res = check_for_updates();
                let _ = tx.send(res);
            });
        }

        app.rescan_library();
        trim_process_working_set();

        if app.config.auto_resume {
            let had_assignments = !app.settings.monitors.is_empty();
            let resumed_ok = app.try_auto_resume();
            if had_assignments && !resumed_ok {
                app.pending_auto_resume = Some((1, Instant::now() + Duration::from_millis(1500)));
            }
        }

        app.sync_tray_tooltip();

        if !app.config.start_minimized {
            app.open_or_focus_window()?;
        }

        Ok(app)
    }

    /// Runs the main Win32 + tray + IPC event loop until the user chooses Exit from the tray
    /// (or `max_seconds` expires in smoke-test mode).
    pub fn run(mut self) -> Result<(), String> {
        let started = Instant::now();
        let mut last_telemetry = Instant::now();
        let mut last_workshop_watch = Instant::now();
        let mut last_playlist_cycle = Instant::now();

        while self.running {
            if let Some(limit) = self.config.max_seconds
                && started.elapsed() >= Duration::from_secs(limit)
            {
                break;
            }

            // 1. Pump UI window messages, reconcile minimize/restore/resize/Snap cleanly, or close-to-tray.
            if let Some(ref mut session) = self.session {
                session.window.pump_messages();
                session.reconcile_window_state();
                session.flush_drag_indicator();
                if session.window.take_close_requested() {
                    if self.settings.close_to_tray && self.tray.is_some() {
                        tracing::info!("closing UI window to system tray (0 MB UI RAM)");
                        self.session = None;
                        trim_process_working_set();
                    } else {
                        self.running = false;
                    }
                }
            }

            // 2. Drain IPC messages from WebView2.
            let pending_ipc: Vec<UiRequest> = self
                .ipc_inbox
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            for req in pending_ipc {
                self.handle_ipc(req);
            }

            // 3. Poll system tray menu commands and global hotkeys.
            let tray_cmds = self
                .tray
                .as_mut()
                .map(SystemTrayIcon::poll_commands)
                .unwrap_or_default();
            for cmd in tray_cmds {
                self.handle_tray(cmd);
            }
            let hotkey_acts = self
                .hotkeys
                .as_mut()
                .map(GlobalHotkeys::poll_actions)
                .unwrap_or_default();
            for act in hotkey_acts {
                match act {
                    HotkeyAction::TogglePause => self.handle_tray(TrayCommand::TogglePause),
                    HotkeyAction::ToggleMute => self.handle_tray(TrayCommand::ToggleMute),
                    HotkeyAction::NextWallpaper => self.handle_tray(TrayCommand::NextWallpaper),
                }
            }

            // 4. Drain completed background Steam Workshop, external free sources, update check, and MSI download results.
            while let Ok(page_res) = self.workshop_rx.try_recv() {
                if let Some(ref err) = page_res.error {
                    tracing::warn!("steam workshop fetch failed: {err}");
                }
                if let Some(ref session) = self.session {
                    session.push_workshop_page(&page_res);
                }
            }
            while let Ok(ext_res) = self.external_rx.try_recv() {
                if let Some(ref err) = ext_res.error {
                    tracing::warn!("external source `{}` failed: {err}", ext_res.source);
                }
                if let Some(ref session) = self.session {
                    session.push_external_page(&ext_res);
                }
            }
            let mut latest_ext_prog: std::collections::HashMap<String, ExternalDownloadProgress> =
                std::collections::HashMap::new();
            while let Ok(p) = self.external_dl_prog_rx.try_recv() {
                latest_ext_prog.insert(p.id.clone(), p);
            }
            if !latest_ext_prog.is_empty()
                && let Some(ref session) = self.session
            {
                for prog in latest_ext_prog.values() {
                    session.push_external_download_progress(prog);
                }
            }
            while let Ok(outcome) = self.external_dl_rx.try_recv() {
                self.active_external_downloads = self.active_external_downloads.saturating_sub(1);
                let (ok, toast) = match outcome.result {
                    Ok(dir) => {
                        self.rescan_library();
                        let toast = if outcome.apply {
                            let target_mon = self.settings.resolved_default_monitor().to_string();
                            if target_mon == "default" {
                                self.settings.monitors.clear();
                            } else {
                                self.settings.monitors.remove("default");
                            }
                            self.settings
                                .set_monitor_wallpaper(target_mon.clone(), dir.clone());
                            let _ = self.settings.save(&self.config_path);
                            match self.supervisor.apply_on_monitor(
                                &target_mon,
                                dir,
                                Some(outcome.title.clone()),
                                &self.settings,
                            ) {
                                Ok(()) => {
                                    self.sync_tray_tooltip();
                                    UiToast {
                                        kind: "ok".into(),
                                        message: format!("Downloaded & applied {}", outcome.title),
                                    }
                                }
                                Err(err) => UiToast {
                                    kind: "error".into(),
                                    message: format!(
                                        "Downloaded {}, launch failed: {err}",
                                        outcome.title
                                    ),
                                },
                            }
                        } else {
                            UiToast {
                                kind: "ok".into(),
                                message: format!("Downloaded {} into Installed", outcome.title),
                            }
                        };
                        (true, toast)
                    }
                    Err(err) => {
                        tracing::warn!(
                            "external wallpaper download `{}` failed: {err}",
                            outcome.id
                        );
                        (
                            false,
                            UiToast {
                                kind: "error".into(),
                                message: err,
                            },
                        )
                    }
                };
                if let Some(ref session) = self.session {
                    session.push_external_download_done(&outcome.id, ok);
                }
                self.push_state_to_ui(Some(toast));
            }
            while let Ok(upd) = self.update_rx.try_recv() {
                let notify_toast = if let Some(ref err) = upd.error {
                    tracing::warn!("update check failed: {err}");
                    None
                } else if upd.update_available {
                    Some(UiToast {
                        kind: "info".into(),
                        message: format!(
                            "Update {} is available",
                            upd.latest_version.as_deref().unwrap_or("new")
                        ),
                    })
                } else {
                    None
                };
                self.latest_update = Some(upd);
                if self.session.is_some() {
                    self.push_state_to_ui(notify_toast);
                }
            }
            let mut latest_prog: Option<UpdateDownloadProgress> = None;
            while let Ok(p) = self.update_progress_rx.try_recv() {
                latest_prog = Some(p);
            }
            if let Some(prog) = latest_prog
                && let Some(ref session) = self.session
            {
                session.push_update_progress(&prog);
            }
            while let Ok(dl_res) = self.install_update_rx.try_recv() {
                self.update_download_in_flight = false;
                match dl_res {
                    Ok(msi_path) => {
                        tracing::info!(
                            msi = %msi_path.display(),
                            "update installer verified; shutting down frame-rust for clean upgrade"
                        );
                        self.pending_update_msi = Some(msi_path);
                        self.running = false;
                        break;
                    }
                    Err(err) => {
                        self.push_state_to_ui(Some(UiToast {
                            kind: "error".into(),
                            message: err,
                        }));
                    }
                }
            }
            if !self.running {
                break;
            }

            // 5. Watch Steam Workshop subscription, download, and content folders for automatic live import.
            let watch_interval = if self.session.is_some() {
                Duration::from_secs(3)
            } else {
                Duration::from_secs(10)
            };
            if last_workshop_watch.elapsed() >= watch_interval {
                last_workshop_watch = Instant::now();
                let newly_sub = self.watcher.poll_newly_subscribed();
                if !newly_sub.is_empty() && self.session.is_some() {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "info".into(),
                        message: format!(
                            "Steam subscription {} detected — if Steam paused the download, start it in Steam Downloads",
                            newly_sub[0]
                        ),
                    }));
                }
                let started_dl = self.watcher.poll_downloading();
                if !started_dl.is_empty() && self.session.is_some() {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "info".into(),
                        message: format!(
                            "Steam is downloading Workshop item {} — it will appear in Installed automatically",
                            started_dl[0]
                        ),
                    }));
                }
                if let Some(added_ids) = self.watcher.poll_changes() {
                    self.rescan_library();
                    let msg = if added_ids.len() == 1 {
                        let id = &added_ids[0];
                        let title = self
                            .library
                            .iter()
                            .find(|w| w.id == *id)
                            .map(|w| w.title.as_str())
                            .unwrap_or(id.as_str());
                        format!("Workshop wallpaper ready: {title}")
                    } else if !added_ids.is_empty() {
                        format!("{} new Workshop wallpapers ready", added_ids.len())
                    } else {
                        "Steam Workshop library updated".to_string()
                    };
                    self.push_state_to_ui(Some(UiToast {
                        kind: "ok".into(),
                        message: msg,
                    }));
                }
            }

            // 6. Automatic Playlist rotation when enabled in Settings.
            let cycle_mins = self.settings.playlist_interval_minutes;
            if cycle_mins > 0
                && !self.supervisor.is_paused()
                && last_playlist_cycle.elapsed() >= Duration::from_secs(u64::from(cycle_mins) * 60)
            {
                last_playlist_cycle = Instant::now();
                self.advance_playlist();
            }

            // 7. Poll background wallpaper worker liveness + periodic RAM telemetry while visible.
            if self.supervisor.poll() {
                self.sync_tray_tooltip();
                let status = self.supervisor.status(&self.settings);
                // If an auto-resumed worker fails right after Windows logon (e.g. Explorer
                // `Progman` not ready yet or transient WebView2 lock), schedule a quiet retry.
                if status.last_error.is_some()
                    && self.config.auto_resume
                    && !self.settings.monitors.is_empty()
                    && started.elapsed() < Duration::from_secs(20)
                    && self.pending_auto_resume.is_none()
                    && self.auto_resume_retries_used < 4
                    && status.worker_count == 0
                {
                    self.auto_resume_retries_used += 1;
                    let attempt = self.auto_resume_retries_used;
                    let delay_ms = match attempt {
                        1 => 1500,
                        2 => 3000,
                        3 => 6000,
                        _ => 10_000,
                    };
                    tracing::info!(
                        attempt,
                        delay_ms,
                        "scheduling startup auto-resume retry after early worker exit"
                    );
                    self.pending_auto_resume =
                        Some((attempt, Instant::now() + Duration::from_millis(delay_ms)));
                } else {
                    let err_toast = status.last_error.map(|msg| UiToast {
                        kind: "error".into(),
                        message: format!("Wallpaper failed: {msg}"),
                    });
                    self.push_state_to_ui(err_toast);
                }
            } else if let Some((attempt, due)) = self.pending_auto_resume
                && Instant::now() >= due
            {
                if self.supervisor.status(&self.settings).worker_count > 0 {
                    self.pending_auto_resume = None;
                } else if self.try_auto_resume() {
                    tracing::info!(attempt, "startup auto-resume succeeded on retry");
                    self.pending_auto_resume = None;
                    self.sync_tray_tooltip();
                    self.push_state_to_ui(None);
                } else if attempt < 4 {
                    self.auto_resume_retries_used = attempt + 1;
                    let delay_ms = match attempt {
                        1 => 3000,
                        2 => 6000,
                        _ => 10_000,
                    };
                    self.pending_auto_resume = Some((
                        attempt + 1,
                        Instant::now() + Duration::from_millis(delay_ms),
                    ));
                } else {
                    self.pending_auto_resume = None;
                }
            } else if last_telemetry.elapsed() >= Duration::from_secs(2) {
                last_telemetry = Instant::now();
                if let Some(ref session) = self.session
                    && session.webview_visible
                    && !session.window.is_minimized()
                {
                    let status = self.supervisor.status(&self.settings);
                    session.push_status_only(&status);
                }
            }

            // Event-driven Win32 wait: 0 ms latency for input/resize/minimize and duplicate-launch
            // single-instance activation, with near-0% idle CPU. Poll faster briefly during overlap
            // wallpaper hotswaps so the retiring worker exits within ~25 ms of frame 1.
            let timeout_ms = if self.supervisor.has_retiring() {
                25
            } else if self.active_external_downloads > 0 {
                50
            } else if self.session.is_none() && self.pending_auto_resume.is_none() {
                1000
            } else {
                250
            };
            let wake_handle = self
                .single_instance
                .as_ref()
                .map(SingleInstanceGuard::activate_event);
            if wait_for_ui_messages_or_event(timeout_ms, wake_handle) {
                tracing::info!("duplicate frame-rust launch detected; restoring existing window");
                if let Err(err) = self.open_or_focus_window() {
                    tracing::error!("failed to restore UI window on activation: {err}");
                }
            }
        }

        // Strict teardown order: destroy WebView2 UI -> unregister hotkeys -> remove tray ->
        // stop workers -> release single-instance mutex so nothing locks install files.
        self.session = None;
        self.hotkeys = None;
        self.tray = None;
        self.supervisor.stop();
        self.single_instance = None;

        // If shutting down for an auto-update, spawn the detached MSI upgrade helper AFTER all
        // workers, UI handles, and mutexes are released so `msiexec` overwrites cleanly and
        // automatically relaunches the upgraded `frame-rust.exe`.
        if let Some(msi_path) = self.pending_update_msi.take() {
            let current_exe = std::env::current_exe().ok();
            if let Err(err) =
                launch_detached_msi_upgrade(&msi_path, std::process::id(), current_exe.as_deref())
            {
                tracing::error!(error = %err, "failed to launch detached MSI updater");
                return Err(err);
            }
        }
        Ok(())
    }

    fn try_auto_resume(&mut self) -> bool {
        let assignments: Vec<(String, PathBuf)> = self
            .settings
            .monitors
            .iter()
            .filter(|(_, a)| a.wallpaper_path.exists())
            .map(|(k, a)| (k.clone(), a.wallpaper_path.clone()))
            .collect();
        if assignments.is_empty() {
            return false;
        }
        let mut all_ok = true;
        if let Some((_, default_path)) = assignments.iter().find(|(k, _)| k == "default") {
            let target_mon = self.settings.resolved_default_monitor().to_string();
            let title = self.find_title_for_path(default_path);
            if let Err(err) = self.supervisor.apply_on_monitor(
                &target_mon,
                default_path.clone(),
                title,
                &self.settings,
            ) {
                tracing::warn!("auto-resume skipped: {err}");
                all_ok = false;
            }
        } else {
            for (mon_key, wp_path) in assignments {
                let title = self.find_title_for_path(&wp_path);
                if let Err(err) =
                    self.supervisor
                        .apply_on_monitor(&mon_key, wp_path, title, &self.settings)
                {
                    tracing::warn!("auto-resume on {mon_key} skipped: {err}");
                    all_ok = false;
                }
            }
        }
        all_ok
    }

    /// Attaches a [`SingleInstanceGuard`] so duplicate launches wake and restore this window.
    pub fn with_single_instance(mut self, guard: SingleInstanceGuard) -> Self {
        self.single_instance = Some(guard);
        self
    }

    fn open_or_focus_window(&mut self) -> Result<(), String> {
        if let Some(ref session) = self.session {
            session.window.focus();
            return Ok(());
        }
        let session = UiSession::open(
            self.previews.clone(),
            Arc::clone(&self.ipc_inbox),
            self.config.devtools,
        )?;
        self.session = Some(session);
        Ok(())
    }

    fn rescan_library(&mut self) {
        self.we_installed =
            frame_scene::resolve_we_assets_dir(self.settings.we_assets_override.as_deref())
                .is_some();
        let scan = scan_wallpaper_library(
            &self.settings.extra_library_dirs,
            self.settings.we_assets_override.as_deref(),
        );
        self.scanned_roots = scan
            .scanned_roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let (items, preview_map) = build_library_items(&scan, &self.settings);
        self.previews.replace_all(preview_map);
        self.library = items;
    }

    fn find_title_for_path(&self, path: &std::path::Path) -> Option<String> {
        let key = normalize_wallpaper_key(path);
        self.library
            .iter()
            .find(|w| w.norm_key == key)
            .map(|w| w.title.clone())
    }

    fn sync_tray_tooltip(&mut self) {
        let paused = self.supervisor.is_paused();
        let muted = self.settings.muted;
        let tip = match self.supervisor.active_path() {
            Some(p) => {
                let title = self
                    .find_title_for_path(p)
                    .unwrap_or_else(|| "Active Wallpaper".to_string());
                if paused {
                    format!("frame-rust — {title} (Paused)")
                } else {
                    format!("frame-rust — {title}")
                }
            }
            None => "frame-rust — Live Wallpaper Engine".to_string(),
        };
        if let Some(ref mut tray) = self.tray {
            tray.update_status(paused, muted, &tip);
        }
    }

    fn push_state_to_ui(&self, toast: Option<UiToast>) {
        let Some(ref session) = self.session else {
            return;
        };
        let monitors = enumerate_monitors().unwrap_or_default();
        let installed_ids: BTreeSet<String> = self.library.iter().map(|w| w.id.clone()).collect();
        let snapshot = UiStateSnapshot {
            library: self.library.clone(),
            scanned_roots: self.scanned_roots.clone(),
            monitors: build_monitor_items(&monitors, &self.settings),
            settings: UiSettingsDto::from(&self.settings),
            status: self.supervisor.status(&self.settings),
            accent: self.accent.clone(),
            config_path: self.config_path.to_string_lossy().into_owned(),
            app_version: CURRENT_VERSION.to_string(),
            we_installed: self.we_installed,
            catalog: list_free_catalog(&installed_ids),
            update_info: self.latest_update.clone(),
            toast,
        };
        session.push_state(&snapshot);
    }

    fn handle_tray(&mut self, cmd: TrayCommand) {
        match cmd {
            TrayCommand::OpenUi => {
                if let Err(err) = self.open_or_focus_window() {
                    tracing::error!("failed to reopen UI window: {err}");
                }
            }
            TrayCommand::NextWallpaper => {
                self.advance_playlist();
            }
            TrayCommand::TogglePause => {
                let next = !self.supervisor.is_paused();
                let res = self.supervisor.set_paused(next, &self.settings);
                self.sync_tray_tooltip();
                let toast = match res {
                    Ok(()) => Some(UiToast {
                        kind: "info".into(),
                        message: if next {
                            "Wallpaper paused (0% GPU)".into()
                        } else {
                            "Wallpaper resumed".into()
                        },
                    }),
                    Err(e) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                };
                self.push_state_to_ui(toast);
            }
            TrayCommand::ToggleMute => {
                self.settings.muted = !self.settings.muted;
                let _ = self.settings.save(&self.config_path);
                let _ = self.supervisor.reload(&self.settings);
                self.sync_tray_tooltip();
                self.push_state_to_ui(Some(UiToast {
                    kind: "info".into(),
                    message: if self.settings.muted {
                        "Audio muted".into()
                    } else {
                        "Audio unmuted".into()
                    },
                }));
            }
            TrayCommand::Reload => {
                let res = self.supervisor.reload(&self.settings);
                self.sync_tray_tooltip();
                let toast = match res {
                    Ok(()) => Some(UiToast {
                        kind: "ok".into(),
                        message: "Wallpaper reloaded".into(),
                    }),
                    Err(e) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                };
                self.push_state_to_ui(toast);
            }
            TrayCommand::Exit => {
                self.running = false;
            }
        }
    }

    fn handle_ipc(&mut self, req: UiRequest) {
        match req {
            UiRequest::Bootstrap => {
                self.push_state_to_ui(None);
            }
            UiRequest::RefreshLibrary => {
                self.rescan_library();
                self.push_state_to_ui(Some(UiToast {
                    kind: "ok".into(),
                    message: format!("Library refreshed ({} wallpapers)", self.library.len()),
                }));
            }
            UiRequest::ApplyWallpaper {
                path,
                title,
                monitor_key,
                save_default,
            } => {
                let wp_path = PathBuf::from(&path);
                let target_mon = monitor_key
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| self.settings.resolved_default_monitor().to_string());
                if save_default.unwrap_or(true) {
                    if target_mon == "default" {
                        self.settings.monitors.clear();
                    } else {
                        self.settings.monitors.remove("default");
                    }
                    self.settings
                        .set_monitor_wallpaper(target_mon.clone(), wp_path.clone());
                    let _ = self.settings.save(&self.config_path);
                }
                let res = self.supervisor.apply_on_monitor(
                    &target_mon,
                    wp_path,
                    title.clone(),
                    &self.settings,
                );
                self.sync_tray_tooltip();
                let toast = match res {
                    Ok(()) => Some(UiToast {
                        kind: "ok".into(),
                        message: format!("Applied {}", title.as_deref().unwrap_or("wallpaper")),
                    }),
                    Err(e) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::StopWallpaper => {
                self.supervisor.stop();
                self.sync_tray_tooltip();
                self.push_state_to_ui(Some(UiToast {
                    kind: "info".into(),
                    message: "Wallpaper stopped".into(),
                }));
            }
            UiRequest::TogglePause => self.handle_tray(TrayCommand::TogglePause),
            UiRequest::ToggleMute => self.handle_tray(TrayCommand::ToggleMute),
            UiRequest::ReloadWallpaper => self.handle_tray(TrayCommand::Reload),
            UiRequest::SaveWallpaperProperties {
                path,
                overrides,
                apply_now,
            } => {
                let wp_path = PathBuf::from(&path);
                self.settings
                    .set_property_overrides_for_path(&wp_path, overrides);
                let save_res = self.settings.save(&self.config_path);
                self.sync_library_overrides();

                let mut reload_err = None;
                if apply_now.unwrap_or(true)
                    && self
                        .supervisor
                        .has_active_path(&normalize_wallpaper_key(&wp_path))
                    && let Err(e) = self.supervisor.reload(&self.settings)
                {
                    reload_err = Some(e);
                }

                let toast = if let Err(e) = save_res {
                    Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    })
                } else if let Some(e) = reload_err {
                    Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    })
                } else {
                    Some(UiToast {
                        kind: "ok".into(),
                        message: "Wallpaper properties saved".into(),
                    })
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::ResetWallpaperProperties { path, apply_now } => {
                let wp_path = PathBuf::from(&path);
                self.settings
                    .set_property_overrides_for_path(&wp_path, BTreeMap::new());
                let _ = self.settings.save(&self.config_path);
                self.sync_library_overrides();
                if apply_now.unwrap_or(true)
                    && self
                        .supervisor
                        .has_active_path(&normalize_wallpaper_key(&wp_path))
                {
                    let _ = self.supervisor.reload(&self.settings);
                }
                self.push_state_to_ui(Some(UiToast {
                    kind: "info".into(),
                    message: "Properties reset to defaults".into(),
                }));
            }
            UiRequest::SaveWallpaperAudio {
                path,
                muted,
                volume,
                apply_now,
            } => {
                let wp_path = PathBuf::from(&path);
                self.settings
                    .set_audio_override_for_path(&wp_path, muted, volume);
                let save_res = self.settings.save(&self.config_path);
                self.sync_library_overrides();

                let mut reload_err = None;
                if apply_now.unwrap_or(true)
                    && self
                        .supervisor
                        .has_active_path(&normalize_wallpaper_key(&wp_path))
                    && let Err(e) = self.supervisor.reload(&self.settings)
                {
                    reload_err = Some(e);
                }

                let toast = if let Err(e) = save_res {
                    Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    })
                } else if let Some(e) = reload_err {
                    Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    })
                } else {
                    let msg = if muted {
                        "Wallpaper audio muted".to_string()
                    } else if let Some(v) = volume {
                        format!("Wallpaper audio set to {v}%")
                    } else {
                        "Wallpaper audio enabled".to_string()
                    };
                    Some(UiToast {
                        kind: "ok".into(),
                        message: msg,
                    })
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::SaveWallpaperDisplay {
                path,
                alignment,
                playback_speed,
                apply_now,
            } => {
                let wp_path = PathBuf::from(&path);
                self.settings
                    .set_display_override_for_path(&wp_path, &alignment, playback_speed);
                let save_res = self.settings.save(&self.config_path);
                self.sync_library_overrides();

                let mut reload_err = None;
                if apply_now.unwrap_or(true)
                    && self
                        .supervisor
                        .has_active_path(&normalize_wallpaper_key(&wp_path))
                    && let Err(e) = self.supervisor.reload(&self.settings)
                {
                    reload_err = Some(e);
                }

                let toast = match (save_res, reload_err) {
                    (Err(e), _) | (_, Some(e)) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                    (Ok(()), None) => Some(UiToast {
                        kind: "ok".into(),
                        message: "Display alignment & speed saved".into(),
                    }),
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::SetDisplayMode { mode } => {
                self.settings.display_mode = mode;
                self.settings.sanitize();
                let mut reload_err = None;
                if self.settings.display_mode == "span" || self.settings.display_mode == "clone" {
                    if let Some(active) = self.supervisor.active_path().map(PathBuf::from) {
                        let title = self.find_title_for_path(&active);
                        self.settings.monitors.clear();
                        self.settings
                            .set_monitor_wallpaper("default", active.clone());
                        if let Err(e) = self.supervisor.apply(active, title, &self.settings) {
                            reload_err = Some(e);
                        }
                    }
                } else if let Err(e) = self.supervisor.reload(&self.settings) {
                    reload_err = Some(e);
                }
                let save_res = self.settings.save(&self.config_path);
                self.sync_tray_tooltip();
                let mode_label = match self.settings.display_mode.as_str() {
                    "span" => "Stretch / Span across all displays",
                    "clone" => "Clone across all displays",
                    _ => "Independent per display",
                };
                let toast = match (save_res, reload_err) {
                    (Err(e), _) | (_, Some(e)) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                    (Ok(()), None) => Some(UiToast {
                        kind: "ok".into(),
                        message: format!("Display mode: {mode_label}"),
                    }),
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::SetDefaultMonitor { monitor_key } => {
                let prev_default = self.settings.resolved_default_monitor().to_string();
                self.settings.default_monitor = monitor_key;
                self.settings.sanitize();
                let new_default = self.settings.resolved_default_monitor().to_string();
                let mut reload_err = None;
                if prev_default != new_default
                    && self.settings.display_mode == "per_monitor"
                    && let Some(active) = self
                        .settings
                        .monitors
                        .get(&prev_default)
                        .map(|a| a.wallpaper_path.clone())
                        .filter(|p| p.exists())
                {
                    let title = self.find_title_for_path(&active);
                    if new_default == "default" {
                        self.settings.monitors.clear();
                    } else {
                        self.settings.monitors.remove(&prev_default);
                        self.settings.monitors.remove("default");
                    }
                    self.settings
                        .set_monitor_wallpaper(new_default.clone(), active.clone());
                    if prev_default != "default" && new_default != "default" {
                        self.supervisor.stop_monitor(&prev_default);
                    }
                    if let Err(e) = self.supervisor.apply_on_monitor(
                        &new_default,
                        active,
                        title,
                        &self.settings,
                    ) {
                        reload_err = Some(e);
                    }
                }
                let save_res = self.settings.save(&self.config_path);
                self.sync_tray_tooltip();
                let label = if new_default == "default" {
                    "All Displays".to_string()
                } else {
                    new_default
                };
                let toast = match (save_res, reload_err) {
                    (Err(e), _) | (_, Some(e)) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                    (Ok(()), None) => Some(UiToast {
                        kind: "ok".into(),
                        message: format!("Default display: {label}"),
                    }),
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::SaveAppRules { rules } => {
                self.settings.app_rules = rules;
                self.settings.sanitize();
                let save_res = self.settings.save(&self.config_path);
                let reload_res = self.supervisor.reload(&self.settings);
                let toast = match (save_res, reload_res) {
                    (Err(e), _) | (_, Err(e)) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                    (Ok(()), Ok(())) => Some(UiToast {
                        kind: "ok".into(),
                        message: format!(
                            "Application rules saved ({} rule{})",
                            self.settings.app_rules.len(),
                            if self.settings.app_rules.len() == 1 {
                                ""
                            } else {
                                "s"
                            }
                        ),
                    }),
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::SavePlaylists {
                playlists,
                active_playlist_id,
            } => {
                self.settings.playlists = playlists;
                self.settings.active_playlist_id = active_playlist_id;
                self.settings.sanitize();
                let save_res = self.settings.save(&self.config_path);
                let toast = match save_res {
                    Ok(()) => Some(UiToast {
                        kind: "ok".into(),
                        message: "Playlists updated".into(),
                    }),
                    Err(e) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::NextWallpaper => {
                self.advance_playlist();
            }
            UiRequest::DeleteDownloadedWallpaper { path } => {
                let wp_path = PathBuf::from(&path);
                if !is_managed_deletable_path(&wp_path) {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "error".into(),
                        message:
                            "Only downloaded or Free Catalog wallpapers can be deleted from disk"
                                .into(),
                    }));
                } else {
                    let norm = normalize_wallpaper_key(&wp_path);
                    if self.supervisor.has_active_path(&norm) {
                        self.supervisor.stop();
                        self.sync_tray_tooltip();
                    }
                    let del_res = if wp_path.is_dir() {
                        std::fs::remove_dir_all(&wp_path)
                    } else {
                        std::fs::remove_file(&wp_path)
                    };
                    match del_res {
                        Ok(()) => {
                            self.settings.remove_imported_wallpaper(&wp_path);
                            self.settings.favorites.retain(|k| k != &norm);
                            for pl in &mut self.settings.playlists {
                                pl.items.retain(|k| k != &norm);
                            }
                            self.settings
                                .monitors
                                .retain(|_, m| normalize_wallpaper_key(&m.wallpaper_path) != norm);
                            let _ = self.settings.save(&self.config_path);
                            self.rescan_library();
                            self.push_state_to_ui(Some(UiToast {
                                kind: "ok".into(),
                                message: "Deleted wallpaper from disk".into(),
                            }));
                        }
                        Err(e) => {
                            self.push_state_to_ui(Some(UiToast {
                                kind: "error".into(),
                                message: format!("Delete failed: {e}"),
                            }));
                        }
                    }
                }
            }
            UiRequest::ImportDroppedPaths { paths } => {
                let mut added = 0usize;
                let mut last_name = String::new();
                for raw in paths {
                    let chosen = PathBuf::from(&raw);
                    if !chosen.exists() {
                        continue;
                    }
                    let target = if chosen.is_dir() {
                        chosen
                    } else if crate::archive::is_supported_archive(&chosen) {
                        match crate::archive::extract_wallpaper_archive(&chosen) {
                            Ok(extracted) => {
                                last_name = extracted.title;
                                added += 1;
                                continue;
                            }
                            Err(err) => {
                                self.push_state_to_ui(Some(UiToast {
                                    kind: "err".into(),
                                    message: err,
                                }));
                                continue;
                            }
                        }
                    } else {
                        let ext = chosen
                            .extension()
                            .and_then(|e| e.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        let fname = chosen
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        if fname == "project.json" || fname == "scene.json" || ext == "pkg" {
                            chosen
                                .parent()
                                .map(std::path::Path::to_path_buf)
                                .unwrap_or(chosen)
                        } else if fname.ends_with(".model3.json")
                            || matches!(
                                ext.as_str(),
                                "mp4"
                                    | "mkv"
                                    | "webm"
                                    | "mov"
                                    | "avi"
                                    | "gif"
                                    | "png"
                                    | "jpg"
                                    | "jpeg"
                                    | "webp"
                                    | "bmp"
                                    | "html"
                                    | "htm"
                                    | "exe"
                            )
                        {
                            chosen
                        } else {
                            continue;
                        }
                    };
                    if let Some(n) = target.file_name().and_then(|s| s.to_str()) {
                        last_name = n.to_string();
                    }
                    if self.settings.add_imported_wallpaper(target) {
                        added += 1;
                    }
                }
                if added > 0 {
                    let _ = self.settings.save(&self.config_path);
                    self.rescan_library();
                    let msg = if added == 1 {
                        format!("Imported {last_name}")
                    } else {
                        format!("Imported {added} wallpapers")
                    };
                    self.push_state_to_ui(Some(UiToast {
                        kind: "ok".into(),
                        message: msg,
                    }));
                } else {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "info".into(),
                        message: "No new supported wallpaper files found in drop".into(),
                    }));
                }
            }
            UiRequest::SaveSettings {
                quality_preset,
                target_fps,
                render_scale_percent,
                particle_density_percent,
                bloom_enabled,
                shadow_quality,
                reflections_enabled,
                ssao_enabled,
                master_volume,
                muted,
                pause_on_fullscreen,
                pause_on_maximized,
                pause_on_battery_saver,
                pause_on_battery,
                mute_on_other_audio,
                display_mode,
                default_monitor,
                global_hotkeys_enabled,
                high_perf_gpu,
                close_to_tray,
                start_with_windows,
                check_for_updates,
                playlist_interval_minutes,
                playlist_favorites_only,
                playlist_shuffle,
                we_assets_override,
                extra_library_dirs,
            } => {
                let old_extra = self.settings.extra_library_dirs.clone();
                let old_assets = self.settings.we_assets_override.clone();

                if let Some(preset) = quality_preset {
                    self.settings.quality_preset = preset;
                }
                self.settings.target_fps = target_fps.clamp(1, 240);
                if let Some(scale) = render_scale_percent {
                    self.settings.render_scale_percent = scale;
                }
                if let Some(pd) = particle_density_percent {
                    self.settings.particle_density_percent = pd;
                }
                if let Some(bloom) = bloom_enabled {
                    self.settings.bloom_enabled = bloom;
                }
                if let Some(sq) = shadow_quality {
                    self.settings.shadow_quality = sq;
                }
                if let Some(refl) = reflections_enabled {
                    self.settings.reflections_enabled = refl;
                }
                if let Some(ssao) = ssao_enabled {
                    self.settings.ssao_enabled = ssao;
                }
                self.settings.master_volume = master_volume.min(100);
                self.settings.muted = muted;
                self.settings.pause_on_fullscreen = pause_on_fullscreen;
                self.settings.pause_on_maximized = pause_on_maximized;
                self.settings.pause_on_battery_saver = pause_on_battery_saver;
                if let Some(pb) = pause_on_battery {
                    self.settings.pause_on_battery = pb;
                }
                if let Some(mo) = mute_on_other_audio {
                    self.settings.mute_on_other_audio = mo;
                }
                if let Some(dm) = display_mode {
                    self.settings.display_mode = dm;
                }
                let mut rescoped_monitor: Option<(String, String, PathBuf)> = None;
                if let Some(def_mon) = default_monitor {
                    let prev_default = self.settings.resolved_default_monitor().to_string();
                    self.settings.default_monitor = def_mon;
                    self.settings.sanitize();
                    let new_default = self.settings.resolved_default_monitor().to_string();
                    if prev_default != new_default
                        && self.settings.display_mode == "per_monitor"
                        && let Some(active) = self
                            .settings
                            .monitors
                            .get(&prev_default)
                            .map(|a| a.wallpaper_path.clone())
                            .filter(|p| p.exists())
                    {
                        if new_default == "default" {
                            self.settings.monitors.clear();
                        } else {
                            self.settings.monitors.remove(&prev_default);
                            self.settings.monitors.remove("default");
                        }
                        self.settings
                            .set_monitor_wallpaper(new_default.clone(), active.clone());
                        rescoped_monitor = Some((prev_default, new_default, active));
                    }
                }
                if let Some(hk) = global_hotkeys_enabled {
                    self.settings.global_hotkeys_enabled = hk;
                }
                self.settings.high_perf_gpu = high_perf_gpu;
                if let Some(ct) = close_to_tray {
                    self.settings.close_to_tray = ct;
                }
                let mut autostart_err: Option<String> = None;
                if let Some(sw) = start_with_windows
                    && sw != self.settings.start_with_windows
                {
                    match crate::autostart::set_autostart_enabled(sw) {
                        Ok(()) => self.settings.start_with_windows = sw,
                        Err(err) => autostart_err = Some(err),
                    }
                }
                if let Some(upd_chk) = check_for_updates {
                    self.settings.check_for_updates = upd_chk;
                }
                if let Some(mins) = playlist_interval_minutes {
                    self.settings.playlist_interval_minutes = mins.min(1440);
                }
                if let Some(fav_only) = playlist_favorites_only {
                    self.settings.playlist_favorites_only = fav_only;
                }
                if let Some(shuf) = playlist_shuffle {
                    self.settings.playlist_shuffle = shuf;
                }
                self.settings.we_assets_override = we_assets_override
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                self.settings.extra_library_dirs = extra_library_dirs
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect();
                self.settings.sanitize();
                self.sync_global_hotkeys();

                let save_res = self.settings.save(&self.config_path);
                if old_extra != self.settings.extra_library_dirs
                    || old_assets != self.settings.we_assets_override
                {
                    self.rescan_library();
                }
                let reload_res = if let Some((prev_mon, new_mon, active)) = rescoped_monitor {
                    let title = self.find_title_for_path(&active);
                    if prev_mon != "default" && new_mon != "default" {
                        self.supervisor.stop_monitor(&prev_mon);
                    }
                    self.supervisor
                        .apply_on_monitor(&new_mon, active, title, &self.settings)
                } else {
                    self.supervisor.reload(&self.settings)
                };
                self.sync_tray_tooltip();

                let toast = match (autostart_err, save_res, reload_res) {
                    (Some(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                    (None, Ok(()), Ok(())) => Some(UiToast {
                        kind: "ok".into(),
                        message: "Settings saved and applied".into(),
                    }),
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::CompleteOnboarding {
                quality_preset,
                target_fps,
                render_scale_percent,
                particle_density_percent,
                bloom_enabled,
                shadow_quality,
                reflections_enabled,
                ssao_enabled,
                pause_on_fullscreen,
                pause_on_maximized,
                pause_on_battery_saver,
                high_perf_gpu,
                close_to_tray,
                start_with_windows,
            } => {
                if let Some(preset) = quality_preset {
                    self.settings.quality_preset = preset;
                }
                if let Some(fps) = target_fps {
                    self.settings.target_fps = fps.clamp(1, 240);
                }
                if let Some(scale) = render_scale_percent {
                    self.settings.render_scale_percent = scale;
                }
                if let Some(pd) = particle_density_percent {
                    self.settings.particle_density_percent = pd;
                }
                if let Some(bloom) = bloom_enabled {
                    self.settings.bloom_enabled = bloom;
                }
                if let Some(sq) = shadow_quality {
                    self.settings.shadow_quality = sq;
                }
                if let Some(refl) = reflections_enabled {
                    self.settings.reflections_enabled = refl;
                }
                if let Some(ssao) = ssao_enabled {
                    self.settings.ssao_enabled = ssao;
                }
                if let Some(v) = pause_on_fullscreen {
                    self.settings.pause_on_fullscreen = v;
                }
                if let Some(v) = pause_on_maximized {
                    self.settings.pause_on_maximized = v;
                }
                if let Some(v) = pause_on_battery_saver {
                    self.settings.pause_on_battery_saver = v;
                }
                if let Some(v) = high_perf_gpu {
                    self.settings.high_perf_gpu = v;
                }
                if let Some(v) = close_to_tray {
                    self.settings.close_to_tray = v;
                }
                let mut autostart_err: Option<String> = None;
                if let Some(sw) = start_with_windows
                    && sw != self.settings.start_with_windows
                {
                    match crate::autostart::set_autostart_enabled(sw) {
                        Ok(()) => self.settings.start_with_windows = sw,
                        Err(err) => autostart_err = Some(err),
                    }
                }
                self.settings.onboarding_completed = true;
                self.settings.sanitize();
                let save_res = self.settings.save(&self.config_path);
                let _ = self.supervisor.reload(&self.settings);
                self.sync_tray_tooltip();

                let toast = match (autostart_err, save_res) {
                    (Some(e), _) | (_, Err(e)) => Some(UiToast {
                        kind: "error".into(),
                        message: e,
                    }),
                    (None, Ok(())) => Some(UiToast {
                        kind: "ok".into(),
                        message: format!(
                            "Setup complete — {} quality @ {} FPS",
                            self.settings.quality_preset, self.settings.target_fps
                        ),
                    }),
                };
                self.push_state_to_ui(toast);
            }
            UiRequest::DismissWorkshopNotice => {
                self.settings.workshop_notice_dismissed = true;
                let _ = self.settings.save(&self.config_path);
                self.push_state_to_ui(None);
            }
            UiRequest::FetchExternalSource { query } => {
                let tx = self.external_tx.clone();
                let installed_ids: BTreeSet<String> =
                    self.library.iter().map(|w| w.id.clone()).collect();
                std::thread::spawn(move || {
                    let result = fetch_external_source_page(&query, &installed_ids);
                    let _ = tx.send(result);
                });
            }
            UiRequest::DownloadExternalWallpaper { item, apply } => {
                let tx = self.external_dl_tx.clone();
                let ptx = self.external_dl_prog_tx.clone();
                let id = item.id.clone();
                let title = item.title.clone();
                self.active_external_downloads = self.active_external_downloads.saturating_add(1);
                std::thread::spawn(move || {
                    let result = download_external_wallpaper_with_progress(&item, |prog| {
                        let _ = ptx.send(prog);
                    });
                    let _ = tx.send(ExternalDownloadOutcome {
                        id,
                        title,
                        apply,
                        result,
                    });
                });
            }
            UiRequest::ToggleFavorite { path } => {
                let wp_path = PathBuf::from(&path);
                let now_fav = self.settings.toggle_favorite(&wp_path);
                let _ = self.settings.save(&self.config_path);
                let norm = normalize_wallpaper_key(&wp_path);
                for item in &mut self.library {
                    if item.norm_key == norm {
                        item.is_favorite = now_fav;
                    }
                }
                self.push_state_to_ui(Some(UiToast {
                    kind: "info".into(),
                    message: if now_fav {
                        "Added to Favorites".into()
                    } else {
                        "Removed from Favorites".into()
                    },
                }));
            }
            UiRequest::BrowseFolder { target } => {
                let owner = self.session.as_ref().map(|s| s.window.raw_hwnd());
                let title = if target == "weAssets" {
                    "Select Wallpaper Engine assets folder"
                } else {
                    "Select Wallpaper Library folder"
                };
                if let Some(chosen) = pick_folder_dialog(owner, title) {
                    if target == "weAssets" {
                        self.settings.we_assets_override = Some(chosen.clone());
                    } else if !self.settings.extra_library_dirs.contains(&chosen) {
                        self.settings.extra_library_dirs.push(chosen.clone());
                    }
                    let _ = self.settings.save(&self.config_path);
                    self.rescan_library();
                    self.push_state_to_ui(Some(UiToast {
                        kind: "ok".into(),
                        message: format!("Selected {}", chosen.display()),
                    }));
                }
            }
            UiRequest::ImportWallpaperFile => {
                let owner = self.session.as_ref().map(|s| s.window.raw_hwnd());
                if let Some(chosen) = pick_wallpaper_file_dialog(owner) {
                    if crate::archive::is_supported_archive(&chosen) {
                        match crate::archive::extract_wallpaper_archive(&chosen) {
                            Ok(extracted) => {
                                self.rescan_library();
                                self.push_state_to_ui(Some(UiToast {
                                    kind: "ok".into(),
                                    message: format!(
                                        "Extracted {} ({}) into library",
                                        extracted.title, extracted.kind_label
                                    ),
                                }));
                            }
                            Err(err) => {
                                self.push_state_to_ui(Some(UiToast {
                                    kind: "err".into(),
                                    message: err,
                                }));
                            }
                        }
                        return;
                    }
                    // If user picked `project.json` or `scene.pkg` inside a wallpaper folder, import the parent folder.
                    let import_target =
                        if chosen
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| {
                                n.eq_ignore_ascii_case("project.json")
                                    || n.eq_ignore_ascii_case("scene.json")
                                    || chosen
                                        .extension()
                                        .is_some_and(|e| e.eq_ignore_ascii_case("pkg"))
                            })
                        {
                            chosen
                                .parent()
                                .map(std::path::Path::to_path_buf)
                                .unwrap_or(chosen)
                        } else {
                            chosen
                        };
                    let name = import_target
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("wallpaper")
                        .to_string();
                    self.settings.add_imported_wallpaper(import_target);
                    let _ = self.settings.save(&self.config_path);
                    self.rescan_library();
                    self.push_state_to_ui(Some(UiToast {
                        kind: "ok".into(),
                        message: format!("Imported {name}"),
                    }));
                }
            }
            UiRequest::ImportWallpaperFolder => {
                let owner = self.session.as_ref().map(|s| s.window.raw_hwnd());
                if let Some(chosen) = pick_folder_dialog(owner, "Import Wallpaper Folder") {
                    let name = chosen
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("folder")
                        .to_string();
                    self.settings.add_imported_wallpaper(chosen);
                    let _ = self.settings.save(&self.config_path);
                    self.rescan_library();
                    self.push_state_to_ui(Some(UiToast {
                        kind: "ok".into(),
                        message: format!("Imported folder {name}"),
                    }));
                }
            }
            UiRequest::RemoveImported { path } => {
                let wp_path = PathBuf::from(&path);
                if self.settings.remove_imported_wallpaper(&wp_path) {
                    let _ = self.settings.save(&self.config_path);
                    self.rescan_library();
                    self.push_state_to_ui(Some(UiToast {
                        kind: "info".into(),
                        message: "Removed imported wallpaper from library".into(),
                    }));
                }
            }
            UiRequest::FetchWorkshop { query } => {
                let tx = self.workshop_tx.clone();
                let installed_ids: BTreeSet<String> =
                    self.library.iter().map(|w| w.id.clone()).collect();
                std::thread::spawn(move || {
                    let result = fetch_workshop_page(&query, &installed_ids);
                    let _ = tx.send(result);
                });
            }
            UiRequest::OpenSteamWorkshop { id } => match open_in_steam_client(&id) {
                Ok(()) => {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "info".into(),
                        message:
                            "Opened in Steam client — subscribe to auto-import when download finishes"
                                .into(),
                    }));
                }
                Err(err) => {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "error".into(),
                        message: err,
                    }));
                }
            },
            UiRequest::OpenSteamWorkshopBrowser { id } => match open_in_browser(&id) {
                Ok(()) => {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "info".into(),
                        message: "Opened Steam Workshop page in browser".into(),
                    }));
                }
                Err(err) => {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "error".into(),
                        message: err,
                    }));
                }
            },
            UiRequest::InstallCatalogItem { id, apply } => match install_catalog_wallpaper(&id) {
                Ok((dir, title)) => {
                    self.rescan_library();
                    let toast = if apply {
                        self.settings.set_monitor_wallpaper("default", dir.clone());
                        let _ = self.settings.save(&self.config_path);
                        match self
                            .supervisor
                            .apply(dir, Some(title.clone()), &self.settings)
                        {
                            Ok(()) => {
                                self.sync_tray_tooltip();
                                UiToast {
                                    kind: "ok".into(),
                                    message: format!("Installed & applied {title}"),
                                }
                            }
                            Err(err) => UiToast {
                                kind: "error".into(),
                                message: format!("Installed {title}, launch failed: {err}"),
                            },
                        }
                    } else {
                        UiToast {
                            kind: "ok".into(),
                            message: format!("Installed {title} into library"),
                        }
                    };
                    self.push_state_to_ui(Some(toast));
                }
                Err(err) => {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "error".into(),
                        message: err,
                    }));
                }
            },
            UiRequest::CheckForUpdates => {
                let tx = self.update_tx.clone();
                self.push_state_to_ui(Some(UiToast {
                    kind: "info".into(),
                    message: "Checking GitHub Releases for updates…".into(),
                }));
                std::thread::spawn(move || {
                    let res = check_for_updates();
                    let _ = tx.send(res);
                });
            }
            UiRequest::InstallUpdate {
                msi_url,
                msi_name,
                release_url,
            } => {
                if let Some(url) = msi_url {
                    if self.update_download_in_flight {
                        return;
                    }
                    self.update_download_in_flight = true;
                    let tx = self.install_update_tx.clone();
                    let ptx = self.update_progress_tx.clone();
                    let expected_size = self.latest_update.as_ref().and_then(|u| u.msi_size_bytes);
                    let expected_sha256 = self
                        .latest_update
                        .as_ref()
                        .and_then(|u| u.msi_sha256.clone());
                    let sha256_sums_url = self
                        .latest_update
                        .as_ref()
                        .and_then(|u| u.sha256_sums_url.clone());
                    std::thread::spawn(move || {
                        let res = download_msi_with_progress(
                            &url,
                            msi_name.as_deref(),
                            expected_size,
                            expected_sha256.as_deref(),
                            sha256_sums_url.as_deref(),
                            |prog| {
                                let _ = ptx.send(prog);
                            },
                        );
                        let _ = tx.send(res);
                    });
                } else if let Some(url) = release_url {
                    let _ = open_external_uri(&url);
                }
            }
            UiRequest::OpenExternalUrl { url } => {
                if let Err(err) = open_external_uri(&url) {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "error".into(),
                        message: err,
                    }));
                }
            }
            UiRequest::OpenLogsFolder => {
                let dir = crate::logs_dir();
                let _ = std::fs::create_dir_all(&dir);
                let _ = Command::new("explorer.exe").arg(&dir).spawn();
            }
            UiRequest::OpenFolder { path } => {
                if let Some(dir) = resolve_existing_dir(&path) {
                    let _ = Command::new("explorer.exe").arg(dir).spawn();
                } else {
                    self.push_state_to_ui(Some(UiToast {
                        kind: "error".into(),
                        message: format!("Folder not found: {path}"),
                    }));
                }
            }
        }
    }

    fn sync_global_hotkeys(&mut self) {
        if self.settings.global_hotkeys_enabled {
            if self.hotkeys.is_none() {
                self.hotkeys = GlobalHotkeys::register_default().ok();
            }
        } else {
            self.hotkeys = None;
        }
    }

    fn sync_library_overrides(&mut self) {
        for item in &mut self.library {
            let p = std::path::Path::new(&item.path);
            item.overrides = self.settings.property_overrides_for_path(p);
            let audio_ov = self.settings.audio_override_for_path(p);
            item.audio_muted = audio_ov.muted;
            item.audio_volume = audio_ov.volume;
            let disp = self.settings.display_override_for_path(p);
            item.alignment = disp.alignment;
            item.playback_speed = disp.playback_speed;
        }
    }

    fn advance_playlist(&mut self) {
        let pool: Vec<&UiWallpaperItem> = if let Some(ref active_id) =
            self.settings.active_playlist_id
            && let Some(pl) = self.settings.playlists.iter().find(|p| &p.id == active_id)
        {
            let set: BTreeSet<&str> = pl.items.iter().map(String::as_str).collect();
            self.library
                .iter()
                .filter(|w| set.contains(w.norm_key.as_str()))
                .collect()
        } else {
            self.library
                .iter()
                .filter(|w| !self.settings.playlist_favorites_only || w.is_favorite)
                .collect()
        };
        if pool.is_empty() {
            return;
        }
        let current_norm = self
            .supervisor
            .active_path()
            .map(normalize_wallpaper_key)
            .unwrap_or_default();
        let next_idx = if pool.len() == 1 {
            0
        } else if self.settings.playlist_shuffle {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |d| d.subsec_nanos() as usize);
            let mut idx = nanos % pool.len();
            if pool[idx].norm_key == current_norm {
                idx = (idx + 1) % pool.len();
            }
            idx
        } else {
            self.playlist_cursor = (self.playlist_cursor + 1) % pool.len();
            if pool[self.playlist_cursor].norm_key == current_norm {
                self.playlist_cursor = (self.playlist_cursor + 1) % pool.len();
            }
            self.playlist_cursor
        };
        let next = pool[next_idx];
        let next_path = PathBuf::from(&next.path);
        let next_title = next.title.clone();
        let target_mon = self.settings.resolved_default_monitor().to_string();
        if target_mon == "default" {
            self.settings.monitors.clear();
        } else {
            self.settings.monitors.remove("default");
        }
        self.settings
            .set_monitor_wallpaper(target_mon.clone(), next_path.clone());
        let _ = self.settings.save(&self.config_path);
        if self
            .supervisor
            .apply_on_monitor(
                &target_mon,
                next_path,
                Some(next_title.clone()),
                &self.settings,
            )
            .is_ok()
        {
            self.sync_tray_tooltip();
            self.push_state_to_ui(Some(UiToast {
                kind: "info".into(),
                message: format!("Switched to {next_title}"),
            }));
        }
    }
}

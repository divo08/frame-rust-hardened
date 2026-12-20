//! Per-monitor WebView2 wallpaper host powered by `wry` (`build_as_child`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use frame_scene::WallpaperProject;
use raw_window_handle::HasWindowHandle;
use serde_json::Value;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{
    MemoryUsageLevel, Rect, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

use crate::error::{Result, WebError};
use crate::protocol::{WALLPAPER_PROTOCOL_SCHEME, build_entry_url, serve_local_asset};
use crate::shim::{
    MediaPlaybackState, MediaPropertiesEvent, MediaThumbnailEvent, MediaTimelineEvent,
    build_apply_general_properties_js, build_apply_user_properties_js, build_audio_dispatch_js,
    build_directory_files_js, build_media_properties_js, build_media_thumbnail_js,
    build_preload_shim_js_with_options, build_resolve_random_file_js, build_set_paused_js,
    project_properties_to_js_map,
};

/// IPC message emitted by the Wallpaper Engine JS shim back to the Rust host.
#[derive(Debug, Clone)]
pub enum WebIpcMessage {
    /// Page finished parsing and `window.__frameBridge` is ready.
    DomReady,
    /// Wallpaper called `window.wallpaperRequestRandomFileForProperty(propertyName, cb)`.
    RequestRandomFile {
        /// Internal request ID to match the JS callback.
        id: u64,
        /// Directory property key from `project.json`.
        property_name: String,
    },
}

/// Configuration for creating a [`WebWallpaperView`].
#[derive(Debug, Clone)]
pub struct WebWallpaperConfig {
    /// Root folder of the web wallpaper on disk.
    pub root_dir: PathBuf,
    /// Relative entry HTML path (e.g. `"index.html"`).
    pub entry_file: String,
    /// Initial physical viewport width.
    pub width: u32,
    /// Initial physical viewport height.
    pub height: u32,
    /// Target FPS reported via `applyGeneralProperties({ fps })`.
    pub target_fps: u32,
    /// UI language reported via `applyGeneralProperties({ language })`.
    pub language: String,
    /// Optional parsed `project.json` for initial `applyUserProperties`.
    pub project: Option<WallpaperProject>,
    /// Enable WebView2 DevTools (default `false` for lower memory/overhead).
    pub devtools: bool,
    /// Mute Chromium/WebView2 audio playback for this web wallpaper.
    pub muted: bool,
    /// Quality render resolution scale percentage (`50..=100`, default `100`).
    pub render_scale_percent: u8,
    /// Prefer high-performance discrete GPU for WebGL instead of integrated `low-power` GPU.
    pub high_perf_gpu: bool,
}

/// Hosted WebView2 child view rendering a Wallpaper Engine HTML/JS wallpaper inside a monitor HWND.
pub struct WebWallpaperView {
    // Field declaration order matters: drop `webview` before `_web_context`.
    webview: WebView,
    _web_context: WebContext,
    paused: bool,
    muted: bool,
    ipc_inbox: Arc<Mutex<Vec<WebIpcMessage>>>,
    directory_bindings: BTreeMap<String, PathBuf>,
    random_counter: usize,
}

fn web_wallpaper_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("frame-rust").join("webview-wallpaper")
}

impl WebWallpaperView {
    /// Builds and attaches a child WebView2 instance to `parent_window` (e.g. `WallpaperWindow`).
    pub fn build_for_window<W: HasWindowHandle>(
        parent_window: &W,
        config: WebWallpaperConfig,
    ) -> Result<Self> {
        let entry_disk = config.root_dir.join(&config.entry_file);
        if !entry_disk.is_file() {
            return Err(WebError::EntryNotFound(entry_disk));
        }

        let initial_user_props = config
            .project
            .as_ref()
            .map(project_properties_to_js_map)
            .unwrap_or_default();
        let initial_user_json = serde_json::to_string(&Value::Object(initial_user_props))
            .map_err(|e| WebError::Serialization(e.to_string()))?;
        let initial_general_json = serde_json::to_string(&serde_json::json!({
            "fps": config.target_fps,
            "language": config.language,
            "__frameMuted": config.muted,
        }))
        .map_err(|e| WebError::Serialization(e.to_string()))?;

        let render_scale = (f32::from(config.render_scale_percent.clamp(50, 100))) / 100.0;
        let preload_js = build_preload_shim_js_with_options(
            &initial_user_json,
            &initial_general_json,
            render_scale,
            !config.high_perf_gpu,
        );
        let root_for_protocol = config.root_dir.clone();
        let entry_url = build_entry_url(&config.entry_file);

        let ipc_inbox: Arc<Mutex<Vec<WebIpcMessage>>> = Arc::new(Mutex::new(Vec::new()));
        let ipc_sink = Arc::clone(&ipc_inbox);

        let bounds = Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(config.width.max(1), config.height.max(1)).into(),
        };

        let data_dir = web_wallpaper_data_dir();
        let _ = std::fs::create_dir_all(&data_dir);

        // Keep `browser_args` 100% identical across all web wallpapers (never toggle `--mute-audio`
        // here; muting is handled at runtime in the preload shim) so WebView2 never rejects a shared
        // `webview-wallpaper` profile with `HRESULT(0x8007139F)` (`ERROR_INVALID_STATE`).
        const BROWSER_ARGS: &str = "\
            --autoplay-policy=no-user-gesture-required \
            --disable-features=msWebOOUI,msPdfOOUI,Translate,OptimizationHints,MediaRouter,BackForwardCache,Prerender2,PaintHolding,SpareRendererForSitePerProcess,LensOverlay,msEdgeSidebarV2,msEdgeMiniMenu,msEdgeWorkspaces,msEdgeShopping \
            --no-first-run \
            --no-default-browser-check \
            --disable-domain-reliability \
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
            --force-gpu-mem-available-mb=96 \
            --disk-cache-size=16777216 \
            --disable-background-timer-throttling \
            --disable-renderer-backgrounding \
            --disable-backgrounding-occluded-windows";

        // Retry briefly if a retiring overlap-hotswap worker is still releasing the WebView2
        // environment lock (`0x8007139F` / `ERROR_INVALID_STATE`).
        let mut last_err = String::new();
        let mut created = None;
        for attempt in 0..3u32 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(250 * u64::from(attempt)));
            }
            let mut web_context = WebContext::new(Some(data_dir.clone()));
            let root_for_protocol = root_for_protocol.clone();
            let ipc_sink = Arc::clone(&ipc_sink);
            let res = WebViewBuilder::new_with_web_context(&mut web_context)
                .with_bounds(bounds)
                .with_background_color((0, 0, 0, 255))
                .with_autoplay(true)
                .with_devtools(config.devtools)
                .with_default_context_menus(config.devtools)
                .with_browser_accelerator_keys(config.devtools)
                .with_https_scheme(true)
                .with_initialization_script(&preload_js)
                .with_additional_browser_args(BROWSER_ARGS)
                .with_custom_protocol(WALLPAPER_PROTOCOL_SCHEME.to_string(), move |_wv_id, req| {
                    serve_local_asset(&root_for_protocol, &req)
                })
                .with_ipc_handler(move |req| {
                    if let Ok(val) = serde_json::from_str::<Value>(req.body()) {
                        let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                        let parsed = match msg_type {
                            "domReady" => Some(WebIpcMessage::DomReady),
                            "requestRandomFile" => Some(WebIpcMessage::RequestRandomFile {
                                id: val.get("id").and_then(Value::as_u64).unwrap_or(0),
                                property_name: val
                                    .get("propertyName")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            }),
                            _ => None,
                        };
                        if let Some(m) = parsed
                            && let Ok(mut guard) = ipc_sink.lock()
                        {
                            guard.push(m);
                        }
                    }
                })
                .with_url(&entry_url)
                .build_as_child(parent_window);
            match res {
                Ok(wv) => {
                    created = Some((wv, web_context));
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                    if !last_err.contains("0x8007139F") && !last_err.contains("8007139f") {
                        break;
                    }
                    tracing::warn!(
                        attempt = attempt + 1,
                        error = %last_err,
                        "transient WebView2 0x8007139F during startup; retrying"
                    );
                }
            }
        }
        let (webview, web_context) = created.ok_or(WebError::WebView(last_err))?;

        tracing::info!(
            url = %entry_url,
            width = config.width,
            height = config.height,
            "initialized WebView2 wallpaper"
        );

        Ok(Self {
            webview,
            _web_context: web_context,
            paused: false,
            muted: config.muted,
            ipc_inbox,
            directory_bindings: BTreeMap::new(),
            random_counter: 0,
        })
    }

    /// Resizes the child WebView2 bounds to match physical monitor dimensions.
    pub fn resize(&self, width: u32, height: u32) -> Result<()> {
        let bounds = Rect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(width.max(1), height.max(1)).into(),
        };
        self.webview
            .set_bounds(bounds)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Pauses or resumes the web wallpaper, invoking `wallpaperPropertyListener.setPaused`
    /// (which suspends `requestAnimationFrame`, `<video>` playback, and CSS animations) and
    /// lowering WebView2 memory target while keeping the last rendered frame visible behind
    /// desktop icons so maximizing/minimizing windows never flashes the bare Windows desktop.
    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        if self.paused == paused {
            return Ok(());
        }
        let js = build_set_paused_js(paused);
        let _ = self.webview.evaluate_script(&js);
        let _ = self.webview.set_memory_usage_level(if paused {
            MemoryUsageLevel::Low
        } else {
            MemoryUsageLevel::Normal
        });
        self.paused = paused;
        Ok(())
    }

    /// Returns whether this web wallpaper is currently paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Mutes or unmutes `<audio>`/`<video>` and Web Audio contexts inside the web wallpaper at runtime.
    pub fn set_muted(&mut self, muted: bool) {
        if self.muted == muted {
            return;
        }
        self.muted = muted;
        let flag = if muted { "true" } else { "false" };
        let js = format!("window.__frameBridge && window.__frameBridge.setMuted({flag});");
        let _ = self.webview.evaluate_script(&js);
    }

    /// Binds a local folder to a `directory` user property (`ondemand` / `fetchall`).
    pub fn bind_directory_property(&mut self, property_name: impl Into<String>, dir: PathBuf) {
        self.directory_bindings.insert(property_name.into(), dir);
    }

    /// Drains queued IPC messages from JavaScript (handling `requestRandomFile` automatically)
    /// and returns all observed messages.
    pub fn pump_ipc(&mut self) -> Vec<WebIpcMessage> {
        let messages = {
            let Ok(mut guard) = self.ipc_inbox.lock() else {
                return Vec::new();
            };
            std::mem::take(&mut *guard)
        };

        for msg in &messages {
            if let WebIpcMessage::RequestRandomFile { id, property_name } = msg {
                let picked = self.pick_random_file(property_name).unwrap_or_default();
                if let Ok(js) = build_resolve_random_file_js(*id, property_name, &picked) {
                    let _ = self.webview.evaluate_script(&js);
                }
            }
        }
        messages
    }

    fn pick_random_file(&mut self, property_name: &str) -> Option<String> {
        let dir = self.directory_bindings.get(property_name)?;
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        if files.is_empty() {
            return None;
        }
        let idx = self.random_counter % files.len();
        self.random_counter = self.random_counter.wrapping_add(1);
        Some(files[idx].to_string_lossy().replace('\\', "/"))
    }

    /// Sends updated user properties to `window.wallpaperPropertyListener.applyUserProperties`.
    pub fn apply_user_properties(&self, props: &BTreeMap<String, Value>) -> Result<()> {
        let js = build_apply_user_properties_js(props)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Sends general settings (`fps`, `language`) to `applyGeneralProperties`.
    pub fn apply_general_properties(&self, fps: u32, language: &str) -> Result<()> {
        let js = build_apply_general_properties_js(fps, language)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Pushes a 128-element stereo audio spectrum (`0..63` L, `64..127` R) to registered listeners.
    pub fn push_audio_spectrum(&self, samples: &[f32; 128]) -> Result<()> {
        let js = build_audio_dispatch_js(samples);
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaStatusListener`.
    pub fn push_media_status(&self, enabled: bool) -> Result<()> {
        let js = format!(
            "window.__frameBridge && window.__frameBridge.dispatchMediaStatus({});",
            if enabled { "true" } else { "false" }
        );
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaPropertiesListener`.
    pub fn push_media_properties(&self, ev: &MediaPropertiesEvent) -> Result<()> {
        let js = build_media_properties_js(ev)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaPlaybackListener`.
    pub fn push_media_playback(&self, state: MediaPlaybackState) -> Result<()> {
        let js = format!(
            "window.__frameBridge && window.__frameBridge.dispatchMediaPlayback({});",
            state as u8
        );
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaTimelineListener`.
    pub fn push_media_timeline(&self, ev: MediaTimelineEvent) -> Result<()> {
        let js = format!(
            "window.__frameBridge && window.__frameBridge.dispatchMediaTimeline({}, {});",
            ev.position, ev.duration
        );
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `wallpaperRegisterMediaThumbnailListener`.
    pub fn push_media_thumbnail(&self, ev: &MediaThumbnailEvent) -> Result<()> {
        let js = build_media_thumbnail_js(ev)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Notifies `userDirectoryFilesAddedOrChanged` or `userDirectoryFilesRemoved`.
    pub fn notify_directory_files(
        &self,
        property_name: &str,
        files: &[String],
        removed: bool,
    ) -> Result<()> {
        let js = build_directory_files_js(property_name, files, removed)?;
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Forwards a monitor-local mouse move event into the DOM for interactive wallpapers.
    pub fn forward_mouse_move(&self, local_x: i32, local_y: i32) -> Result<()> {
        let js = format!(
            "window.__frameBridge && window.__frameBridge.dispatchMouseMove({local_x}, {local_y});"
        );
        self.webview
            .evaluate_script(&js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }
}

/// Resolves either a WE web wallpaper folder (with `project.json`) or a direct `.html` file
/// into `(root_dir, relative_entry, optional_project)`.
pub fn resolve_web_wallpaper_input(
    input: &Path,
) -> Result<(PathBuf, String, Option<WallpaperProject>)> {
    if input.is_dir() {
        let proj_path = input.join("project.json");
        if proj_path.is_file() {
            let project = WallpaperProject::load_from_dir(input)
                .map_err(|e| WebError::WebView(e.to_string()))?;
            let entry_abs = project
                .resolve_entry_path(input)
                .map_err(|e| WebError::WebView(e.to_string()))?;
            if !entry_abs.is_file() {
                return Err(WebError::EntryNotFound(entry_abs));
            }
            return Ok((input.to_path_buf(), project.file.clone(), Some(project)));
        }
        let default_index = input.join("index.html");
        if default_index.is_file() {
            return Ok((input.to_path_buf(), "index.html".to_string(), None));
        }
        return Err(WebError::EntryNotFound(default_index));
    }

    if input.is_file() {
        let root = input
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let file_name = input
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("index.html")
            .to_string();
        return Ok((root, file_name, None));
    }

    Err(WebError::EntryNotFound(input.to_path_buf()))
}

//! Clean, MIT/Apache-licensed thin dynamic FFI loader for `libmpv` API v2.x
//! via `libloading` (zero static LGPL/GPL linking).
//!
//! All function signatures and enum values match upstream `include/mpv/client.h`
//! ABI v2.x.

use std::ffi::{CStr, CString, c_char, c_double, c_int, c_ulong, c_void};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use libloading::Library;

use crate::error::{Result, VideoError};

/// Opaque `mpv_handle` C struct.
#[repr(C)]
pub struct RawMpvHandle {
    _private: [u8; 0],
}

/// `mpv_format` enum values from `include/mpv/client.h`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum MpvFormat {
    /// Invalid/none (`0`).
    None = 0,
    /// `char*` UTF-8 string (`1`).
    String = 1,
    /// OSD-formatted string (`2`).
    OsdString = 2,
    /// `int` boolean `0` or `1` (`3`).
    Flag = 3,
    /// `int64_t` signed 64-bit integer (`4`).
    Int64 = 4,
    /// `double` 64-bit float (`5`).
    Double = 5,
}

/// `mpv_event_id` subset used for non-blocking event draining.
pub const MPV_EVENT_NONE: c_int = 0;
/// Player shutdown event (`mpv_event_id::MPV_EVENT_SHUTDOWN`).
pub const MPV_EVENT_SHUTDOWN: c_int = 1;
/// Log message event (`mpv_event_id::MPV_EVENT_LOG_MESSAGE`).
pub const MPV_EVENT_LOG_MESSAGE: c_int = 2;

/// `struct mpv_event` layout from `include/mpv/client.h`.
#[repr(C)]
#[derive(Debug)]
pub struct MpvEvent {
    /// Event identifier (`mpv_event_id`).
    pub event_id: c_int,
    /// Associated mpv error code (for async replies).
    pub error: c_int,
    /// Request user data.
    pub reply_userdata: u64,
    /// Event-specific payload pointer.
    pub data: *mut c_void,
}

type FnClientApiVersion = unsafe extern "C" fn() -> c_ulong;
type FnCreate = unsafe extern "C" fn() -> *mut RawMpvHandle;
type FnInitialize = unsafe extern "C" fn(*mut RawMpvHandle) -> c_int;
type FnTerminateDestroy = unsafe extern "C" fn(*mut RawMpvHandle);
type FnSetOption =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnSetOptionString =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, *const c_char) -> c_int;
type FnSetProperty =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnSetPropertyString =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, *const c_char) -> c_int;
type FnGetProperty =
    unsafe extern "C" fn(*mut RawMpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnCommand = unsafe extern "C" fn(*mut RawMpvHandle, *const *const c_char) -> c_int;
type FnWaitEvent = unsafe extern "C" fn(*mut RawMpvHandle, c_double) -> *const MpvEvent;
type FnErrorString = unsafe extern "C" fn(c_int) -> *const c_char;
type FnFree = unsafe extern "C" fn(*mut c_void);

/// Dynamically loaded `libmpv` shared library (`libmpv-2.dll` / `mpv-2.dll`) with
/// resolved C API v2.x function pointers.
pub struct MpvLibrary {
    // Kept alive for the lifetime of all resolved function pointers and `MpvHandle`s.
    _lib: Library,
    loaded_path: PathBuf,
    api_major: u64,
    api_minor: u64,
    fn_create: FnCreate,
    fn_initialize: FnInitialize,
    fn_terminate_destroy: FnTerminateDestroy,
    fn_set_option: FnSetOption,
    fn_set_option_string: FnSetOptionString,
    fn_set_property: FnSetProperty,
    fn_set_property_string: FnSetPropertyString,
    fn_get_property: FnGetProperty,
    fn_command: FnCommand,
    fn_wait_event: FnWaitEvent,
    fn_error_string: FnErrorString,
    fn_free: FnFree,
}

impl std::fmt::Debug for MpvLibrary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MpvLibrary")
            .field("loaded_path", &self.loaded_path)
            .field(
                "api_version",
                &format!("{}.{}", self.api_major, self.api_minor),
            )
            .finish()
    }
}

/// Builds the deterministic DLL search list for `libmpv-2.dll` / `mpv-2.dll`.
///
/// Only checks an explicit override, an absolute `FRAME_MPV_DLL` path, and the
/// executable directory (plus its controlled `bin/` subdirectory) to avoid
/// CWD/PATH DLL hijacking.
#[must_use]
pub fn candidate_mpv_dll_paths(explicit_override: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = explicit_override {
        paths.push(p.to_path_buf());
    }
    if let Ok(env_path) = std::env::var("FRAME_MPV_DLL")
        && !env_path.trim().is_empty()
    {
        let p = PathBuf::from(env_path);
        if p.is_absolute() {
            paths.push(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        paths.push(dir.join("libmpv-2.dll"));
        paths.push(dir.join("mpv-2.dll"));
        paths.push(dir.join("bin").join("libmpv-2.dll"));
        paths.push(dir.join("bin").join("mpv-2.dll"));
    }
    paths
}

impl MpvLibrary {
    /// Dynamically loads `libmpv` from an explicit path, an absolute `FRAME_MPV_DLL`,
    /// or adjacent to the executable (`<exe_dir>` and `<exe_dir>/bin`).
    pub fn load(explicit_override: Option<&Path>) -> Result<Arc<Self>> {
        let candidates = candidate_mpv_dll_paths(explicit_override);
        let mut last_error = String::from("no candidates attempted");

        for candidate in &candidates {
            if !candidate.is_file() {
                continue;
            }
            let load_result = {
                #[cfg(windows)]
                {
                    // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR (0x100) |
                    // LOAD_LIBRARY_SEARCH_APPLICATION_DIR (0x200) |
                    // LOAD_LIBRARY_SEARCH_SYSTEM32 (0x800)
                    const SAFE_LOAD_FLAGS: u32 = 0x0000_0100 | 0x0000_0200 | 0x0000_0800;
                    // SAFETY: Loading a verified-path `libmpv` DLL via restricted Windows search
                    // flags so transitive dependencies cannot hijack from CWD/PATH. ABI major
                    // version and all required symbol names are validated immediately below.
                    unsafe {
                        libloading::os::windows::Library::load_with_flags(
                            candidate,
                            SAFE_LOAD_FLAGS,
                        )
                        .map(Library::from)
                    }
                }
                #[cfg(not(windows))]
                {
                    // SAFETY: Loading `libmpv` from an explicit or executable-adjacent path.
                    unsafe { Library::new(candidate) }
                }
            };
            match load_result {
                Ok(lib) => {
                    return Self::from_library(lib, candidate.clone()).map(Arc::new);
                }
                Err(err) => {
                    last_error = err.to_string();
                }
            }
        }

        Err(VideoError::LibraryNotFound {
            searched: candidates,
            last_error,
        })
    }

    fn from_library(lib: Library, loaded_path: PathBuf) -> Result<Self> {
        // SAFETY: Resolving standard C symbols exported by `libmpv` ABI v2.x (`client.h`).
        // The function pointers stay valid strictly because `_lib` is stored inside `Self`
        // and never dropped before any `MpvHandle` referencing `Arc<MpvLibrary>`.
        unsafe {
            let fn_version: FnClientApiVersion = load_sym(&lib, b"mpv_client_api_version\0")?;
            let version = u64::from(fn_version());
            let api_major = version >> 16;
            let api_minor = version & 0xFFFF;
            if api_major != 2 {
                return Err(VideoError::UnsupportedApiVersion {
                    major: api_major,
                    minor: api_minor,
                });
            }

            let fn_create: FnCreate = load_sym(&lib, b"mpv_create\0")?;
            let fn_initialize: FnInitialize = load_sym(&lib, b"mpv_initialize\0")?;
            let fn_terminate_destroy: FnTerminateDestroy =
                load_sym(&lib, b"mpv_terminate_destroy\0")?;
            let fn_set_option: FnSetOption = load_sym(&lib, b"mpv_set_option\0")?;
            let fn_set_option_string: FnSetOptionString =
                load_sym(&lib, b"mpv_set_option_string\0")?;
            let fn_set_property: FnSetProperty = load_sym(&lib, b"mpv_set_property\0")?;
            let fn_set_property_string: FnSetPropertyString =
                load_sym(&lib, b"mpv_set_property_string\0")?;
            let fn_get_property: FnGetProperty = load_sym(&lib, b"mpv_get_property\0")?;
            let fn_command: FnCommand = load_sym(&lib, b"mpv_command\0")?;
            let fn_wait_event: FnWaitEvent = load_sym(&lib, b"mpv_wait_event\0")?;
            let fn_error_string: FnErrorString = load_sym(&lib, b"mpv_error_string\0")?;
            let fn_free: FnFree = load_sym(&lib, b"mpv_free\0")?;

            tracing::info!(
                path = %loaded_path.display(),
                api_major,
                api_minor,
                "loaded libmpv dynamically"
            );

            Ok(Self {
                _lib: lib,
                loaded_path,
                api_major,
                api_minor,
                fn_create,
                fn_initialize,
                fn_terminate_destroy,
                fn_set_option,
                fn_set_option_string,
                fn_set_property,
                fn_set_property_string,
                fn_get_property,
                fn_command,
                fn_wait_event,
                fn_error_string,
                fn_free,
            })
        }
    }

    /// Returns the path from which `libmpv` was loaded.
    #[must_use]
    pub fn loaded_path(&self) -> &Path {
        &self.loaded_path
    }

    /// Returns the `(major, minor)` client API version reported by `libmpv`.
    #[must_use]
    pub const fn api_version(&self) -> (u64, u64) {
        (self.api_major, self.api_minor)
    }

    /// Creates a new uninitialized RAII [`MpvHandle`].
    pub fn create_handle(self: &Arc<Self>) -> Result<MpvHandle> {
        // SAFETY: `fn_create` is a validated symbol from the live `MpvLibrary`.
        let raw = unsafe { (self.fn_create)() };
        if raw.is_null() {
            return Err(VideoError::CreateFailed);
        }
        Ok(MpvHandle {
            raw,
            lib: Arc::clone(self),
        })
    }

    fn error_string(&self, code: c_int) -> String {
        // SAFETY: `mpv_error_string` returns a static NUL-terminated UTF-8 string for any `code`.
        let ptr = unsafe { (self.fn_error_string)(code) };
        if ptr.is_null() {
            return format!("mpv error {code}");
        }
        // SAFETY: `ptr` is non-null and points to a static C string owned by libmpv.
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

/// # Safety
/// Caller must ensure `T` matches the exact C ABI signature of `symbol_nul`.
unsafe fn load_sym<T: Copy>(lib: &Library, symbol_nul: &'static [u8]) -> Result<T> {
    // SAFETY: Caller verified `T` matches the exported C symbol ABI; copying the raw
    // function pointer is sound because `lib` is retained inside `MpvLibrary`.
    let sym = unsafe { lib.get::<T>(symbol_nul) }.map_err(|err| {
        let name = std::str::from_utf8(&symbol_nul[..symbol_nul.len().saturating_sub(1)])
            .unwrap_or("<non-utf8>");
        VideoError::MissingSymbol {
            symbol: name,
            detail: err.to_string(),
        }
    })?;
    Ok(*sym)
}

/// RAII wrapper around `mpv_handle*` that calls `mpv_terminate_destroy` on drop
/// while keeping `Arc<MpvLibrary>` alive until after teardown completes.
pub struct MpvHandle {
    raw: *mut RawMpvHandle,
    lib: Arc<MpvLibrary>,
}

impl MpvHandle {
    /// Calls `mpv_initialize` after all pre-init options (like `wid`, `vo`, `hwdec`) are set.
    pub fn initialize(&self) -> Result<()> {
        // SAFETY: `self.raw` is a valid live `mpv_handle`.
        let code = unsafe { (self.lib.fn_initialize)(self.raw) };
        self.check("mpv_initialize", code)
    }

    /// Sets a pre-init string option via `mpv_set_option_string`.
    pub fn set_option_string(&self, name: &str, value: &str) -> Result<()> {
        let c_name = to_cstring(name)?;
        let c_val = to_cstring(value)?;
        // SAFETY: Both C strings are NUL-terminated and outlive the synchronous C call.
        let code =
            unsafe { (self.lib.fn_set_option_string)(self.raw, c_name.as_ptr(), c_val.as_ptr()) };
        self.check(&format!("mpv_set_option_string({name}={value})"), code)
    }

    /// Sets a pre-init 64-bit integer option (e.g., `wid` = Win32 `HWND` as `i64`).
    pub fn set_option_i64(&self, name: &str, mut value: i64) -> Result<()> {
        let c_name = to_cstring(name)?;
        // SAFETY: `value` is a valid mutable `i64` matching `MpvFormat::Int64`.
        let code = unsafe {
            (self.lib.fn_set_option)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Int64 as c_int,
                std::ptr::from_mut(&mut value).cast(),
            )
        };
        self.check(&format!("mpv_set_option({name}={value})"), code)
    }

    /// Sets a runtime string property via `mpv_set_property_string`.
    pub fn set_property_string(&self, name: &str, value: &str) -> Result<()> {
        let c_name = to_cstring(name)?;
        let c_val = to_cstring(value)?;
        // SAFETY: Both C strings are NUL-terminated and valid for the duration of the call.
        let code =
            unsafe { (self.lib.fn_set_property_string)(self.raw, c_name.as_ptr(), c_val.as_ptr()) };
        self.check(&format!("mpv_set_property_string({name}={value})"), code)
    }

    /// Sets a runtime boolean property (`MPV_FORMAT_FLAG`).
    pub fn set_property_flag(&self, name: &str, value: bool) -> Result<()> {
        let c_name = to_cstring(name)?;
        let mut flag: c_int = i32::from(value);
        // SAFETY: `flag` is a valid `c_int` matching `MpvFormat::Flag`.
        let code = unsafe {
            (self.lib.fn_set_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Flag as c_int,
                std::ptr::from_mut(&mut flag).cast(),
            )
        };
        self.check(&format!("mpv_set_property_flag({name}={value})"), code)
    }

    /// Sets a runtime floating-point property (`MPV_FORMAT_DOUBLE`).
    pub fn set_property_f64(&self, name: &str, mut value: f64) -> Result<()> {
        let c_name = to_cstring(name)?;
        // SAFETY: `value` is a valid `f64` matching `MpvFormat::Double`.
        let code = unsafe {
            (self.lib.fn_set_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Double as c_int,
                std::ptr::from_mut(&mut value).cast(),
            )
        };
        self.check(&format!("mpv_set_property_f64({name}={value})"), code)
    }

    /// Reads an optional string property (`MPV_FORMAT_STRING`) and frees libmpv's allocation.
    #[must_use]
    pub fn get_property_string(&self, name: &str) -> Option<String> {
        let c_name = to_cstring(name).ok()?;
        let mut out_ptr: *mut c_char = std::ptr::null_mut();
        // SAFETY: `out_ptr` receives an owned libmpv C string allocation when return >= 0.
        let code = unsafe {
            (self.lib.fn_get_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::String as c_int,
                std::ptr::from_mut(&mut out_ptr).cast(),
            )
        };
        if code < 0 || out_ptr.is_null() {
            return None;
        }
        // SAFETY: `out_ptr` is non-null, NUL-terminated, and freed immediately via `mpv_free`.
        let s = unsafe { CStr::from_ptr(out_ptr) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `out_ptr` was allocated by `mpv_get_property(MPV_FORMAT_STRING)`.
        unsafe {
            (self.lib.fn_free)(out_ptr.cast());
        }
        Some(s)
    }

    /// Reads an optional `i64` property (`MPV_FORMAT_INT64`).
    #[must_use]
    pub fn get_property_i64(&self, name: &str) -> Option<i64> {
        let c_name = to_cstring(name).ok()?;
        let mut out: i64 = 0;
        // SAFETY: `out` is valid writable `i64` memory matching `MpvFormat::Int64`.
        let code = unsafe {
            (self.lib.fn_get_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Int64 as c_int,
                std::ptr::from_mut(&mut out).cast(),
            )
        };
        (code >= 0).then_some(out)
    }

    /// Reads an optional `f64` property (`MPV_FORMAT_DOUBLE`).
    #[must_use]
    pub fn get_property_f64(&self, name: &str) -> Option<f64> {
        let c_name = to_cstring(name).ok()?;
        let mut out: f64 = 0.0;
        // SAFETY: `out` is valid writable `f64` memory matching `MpvFormat::Double`.
        let code = unsafe {
            (self.lib.fn_get_property)(
                self.raw,
                c_name.as_ptr(),
                MpvFormat::Double as c_int,
                std::ptr::from_mut(&mut out).cast(),
            )
        };
        (code >= 0).then_some(out)
    }

    /// Executes an mpv command array (e.g., `&["loadfile", path, "replace"]`).
    pub fn command(&self, args: &[&str]) -> Result<()> {
        let mut c_strings = Vec::with_capacity(args.len());
        for a in args {
            c_strings.push(to_cstring(a)?);
        }
        let mut ptrs: Vec<*const c_char> = c_strings.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());

        // SAFETY: `ptrs` is a NULL-terminated array of NUL-terminated UTF-8 strings alive
        // for the synchronous duration of `mpv_command`.
        let code = unsafe { (self.lib.fn_command)(self.raw, ptrs.as_ptr()) };
        self.check(&format!("mpv_command({args:?})"), code)
    }

    /// Drains all currently queued mpv events without blocking. Returns `true` if
    /// `MPV_EVENT_SHUTDOWN` was observed.
    pub fn drain_events(&self) -> bool {
        let mut saw_shutdown = false;
        loop {
            // SAFETY: Calling `mpv_wait_event` with `timeout = 0.0` is non-blocking and returns
            // a valid pointer owned by `self.raw` until the next `mpv_wait_event` call.
            let ev_ptr = unsafe { (self.lib.fn_wait_event)(self.raw, 0.0) };
            if ev_ptr.is_null() {
                break;
            }
            // SAFETY: `ev_ptr` is non-null and aligned to `MpvEvent`.
            let event_id = unsafe { (*ev_ptr).event_id };
            if event_id == MPV_EVENT_NONE {
                break;
            }
            if event_id == MPV_EVENT_SHUTDOWN {
                saw_shutdown = true;
            }
        }
        saw_shutdown
    }

    fn check(&self, op: &str, code: c_int) -> Result<()> {
        if code >= 0 {
            Ok(())
        } else {
            Err(VideoError::MpvApi {
                operation: op.to_string(),
                code,
                message: self.lib.error_string(code),
            })
        }
    }
}

impl Drop for MpvHandle {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` is exclusively owned by this `MpvHandle`, and `self.lib`
            // (`Arc<MpvLibrary>`) is dropped AFTER `Drop::drop` finishes, keeping the DLL loaded.
            unsafe {
                (self.lib.fn_terminate_destroy)(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

fn to_cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_| VideoError::InteriorNul(s.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_dll_paths_respects_explicit_override_first() {
        let custom = Path::new("C:/custom/libmpv-2.dll");
        let list = candidate_mpv_dll_paths(Some(custom));
        assert_eq!(list[0], custom);
        assert!(
            !list
                .iter()
                .any(|p| p == Path::new("third_party/mpv/libmpv-2.dll"))
        );
        assert!(!list.iter().any(|p| p == Path::new("libmpv-2.dll")));
        assert!(!list.iter().any(|p| p == Path::new("mpv-2.dll")));
    }

    #[test]
    fn rejects_interior_nul_strings() {
        assert!(to_cstring("bad\0str").is_err());
        assert!(to_cstring("ok").is_ok());
    }
}

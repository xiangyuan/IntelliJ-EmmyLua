//! Locates the Lua 5.4 API inside the host process at runtime.
//!
//! In the Unity Editor, Lua lives inside `xlua.bundle` (macOS) / `xlua.dll` (Windows), loaded by
//! Mono. On macOS that image is not part of the global symbol namespace, so a plain
//! `dlsym(RTLD_DEFAULT, "lua_sethook")` (what emmy_core does) can fail. Instead we enumerate the
//! loaded images, re-open the xlua one by its full path with `RTLD_NOLOAD` (returns a handle to
//! the already-loaded image, never loads anything new) and `dlsym` from that handle.

use super::LuaApi;

/// Result of a successful lookup.
pub struct Loaded {
    pub api: LuaApi,
    /// Path (or module name) the API was resolved from, for logging.
    pub origin: String,
}

/// `hint`: optional full path / module name of the Lua module, tried first.
pub fn load(hint: Option<&str>) -> Result<Loaded, String> {
    imp::load(hint)
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::ffi::{c_char, c_void, CStr, CString};

    unsafe fn try_handle(handle: *mut c_void, origin: String) -> Result<Loaded, String> {
        let api = LuaApi::resolve(|sym| libc::dlsym(handle, sym.as_ptr()))?;
        super::super::check_registry_index(libc::dlsym(handle, c"xlua_get_registry_index".as_ptr()))?;
        Ok(Loaded { api, origin })
    }

    unsafe fn has(handle: *mut c_void, sym: &CStr) -> bool {
        !libc::dlsym(handle, sym.as_ptr()).is_null()
    }

    unsafe fn open_noload(path: &str) -> *mut c_void {
        match CString::new(path) {
            Ok(c) => libc::dlopen(c.as_ptr(), libc::RTLD_NOLOAD | libc::RTLD_LAZY),
            Err(_) => std::ptr::null_mut(),
        }
    }

    #[cfg(target_os = "macos")]
    fn loaded_images() -> Vec<String> {
        extern "C" {
            fn _dyld_image_count() -> u32;
            fn _dyld_get_image_name(image_index: u32) -> *const c_char;
        }
        let mut out = Vec::new();
        unsafe {
            for i in 0.._dyld_image_count() {
                let p = _dyld_get_image_name(i);
                if !p.is_null() {
                    out.push(CStr::from_ptr(p).to_string_lossy().into_owned());
                }
            }
        }
        out
    }

    #[cfg(not(target_os = "macos"))]
    fn loaded_images() -> Vec<String> {
        // /proc/self/maps lists every mapped file; good enough for Linux editors.
        let mut out: Vec<String> = std::fs::read_to_string("/proc/self/maps")
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_whitespace().nth(5).map(str::to_owned))
            .filter(|p| p.starts_with('/'))
            .collect();
        out.dedup();
        out
    }

    pub fn load(hint: Option<&str>) -> Result<Loaded, String> {
        let sethook = c"lua_sethook";
        let xlua_marker = c"xlua_get_lib_version";
        let mut tried = Vec::new();

        unsafe {
            if let Some(h) = hint.filter(|h| !h.is_empty()) {
                let handle = open_noload(h);
                if !handle.is_null() && has(handle, sethook) {
                    return try_handle(handle, h.to_owned());
                }
                tried.push(format!("hint {h}"));
            }

            // Prefer images that look like xlua and export both xlua and Lua symbols.
            let images = loaded_images();
            let mut fallback: Option<(*mut c_void, String)> = None;
            for path in images {
                let lower = path.to_ascii_lowercase();
                let named_xlua = lower.contains("xlua");
                if !named_xlua && fallback.is_some() {
                    continue;
                }
                let handle = open_noload(&path);
                if handle.is_null() || !has(handle, sethook) {
                    continue;
                }
                if named_xlua && has(handle, xlua_marker) {
                    return try_handle(handle, path);
                }
                if fallback.is_none() {
                    fallback = Some((handle, path));
                }
            }
            if let Some((handle, path)) = fallback {
                return try_handle(handle, path);
            }
            tried.push("loaded images".into());

            // Last resort: global namespace (works when Lua is linked into the executable).
            if has(libc::RTLD_DEFAULT, sethook) {
                return try_handle(libc::RTLD_DEFAULT, "RTLD_DEFAULT".into());
            }
            tried.push("RTLD_DEFAULT".into());
        }
        Err(format!("Lua 5.4 API not found (tried: {})", tried.join(", ")))
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::{c_char, c_void};

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn load(hint: Option<&str>) -> Result<Loaded, String> {
        let mut names: Vec<&str> = Vec::new();
        if let Some(h) = hint.filter(|h| !h.is_empty()) {
            names.push(h);
        }
        names.extend(["xlua.dll", "xlua"]);
        for name in &names {
            unsafe {
                let module = GetModuleHandleW(wide(name).as_ptr());
                if module.is_null() || GetProcAddress(module, c"lua_sethook".as_ptr()).is_null() {
                    continue;
                }
                let api = LuaApi::resolve(|sym| GetProcAddress(module, sym.as_ptr()))?;
                super::super::check_registry_index(GetProcAddress(module, c"xlua_get_registry_index".as_ptr()))?;
                return Ok(Loaded { api, origin: (*name).to_owned() });
            }
        }
        Err(format!("Lua 5.4 API not found (tried: {})", names.join(", ")))
    }
}

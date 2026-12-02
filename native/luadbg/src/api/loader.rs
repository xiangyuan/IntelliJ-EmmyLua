//! Locates the Lua 5.4 API inside the host process at runtime.
//!
//! In the Unity Editor, Lua lives inside `xlua.bundle` (macOS) / `xlua.dll` (Windows), loaded by
//! Mono. On macOS that image is not part of the global symbol namespace, so a plain
//! `dlsym(RTLD_DEFAULT, "lua_sethook")` (what emmy_core does) can fail. Instead we enumerate the
//! loaded images, re-open the xlua one by its full path with `RTLD_NOLOAD` (returns a handle to
//! the already-loaded image, never loads anything new) and `dlsym` from that handle.

use super::{LuaApi, XluaToCsObjSafeFn};

/// Result of a successful lookup.
pub struct Loaded {
    pub api: LuaApi,
    /// Path (or module name) the API was resolved from, for logging.
    pub origin: String,
    /// Optional `xlua_tocsobj_safe` function pointer for C# userdata inspection.
    pub xlua_tocsobj_safe: Option<XluaToCsObjSafeFn>,
}

/// `hint`: optional full path / module name of the Lua module, tried first.
pub fn load(hint: Option<&str>) -> Result<Loaded, String> {
    imp::load(hint)
}

unsafe fn to_csobj_fn(p: *mut std::ffi::c_void) -> Option<XluaToCsObjSafeFn> {
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute::<*mut std::ffi::c_void, XluaToCsObjSafeFn>(p))
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::ffi::{c_char, c_void, CStr, CString};

    unsafe fn try_handle(handle: *mut c_void, origin: String) -> Result<Loaded, String> {
        let api = LuaApi::resolve(|sym| libc::dlsym(handle, sym.as_ptr()))?;
        super::super::check_registry_index(libc::dlsym(handle, c"xlua_get_registry_index".as_ptr()))?;
        let xlua_tocsobj_safe = to_csobj_fn(libc::dlsym(handle, c"xlua_tocsobj_safe".as_ptr()));
        Ok(Loaded { api, origin, xlua_tocsobj_safe })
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

    const TH32CS_SNAPMODULE: u32 = 0x0000_0008;
    const TH32CS_SNAPMODULE32: u32 = 0x0000_0010;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    #[repr(C)]
    struct ModuleEntry32W {
        dw_size: u32,
        th32_module_id: u32,
        th32_process_id: u32,
        glblcnt_usage: u32,
        proccnt_usage: u32,
        mod_base_addr: *mut u8,
        mod_base_size: u32,
        h_module: *mut c_void,
        sz_module: [u16; 256],
        sz_exe_path: [u16; 260],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn GetCurrentProcessId() -> u32;
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
        fn Module32FirstW(snapshot: *mut c_void, entry: *mut ModuleEntry32W) -> i32;
        fn Module32NextW(snapshot: *mut c_void, entry: *mut ModuleEntry32W) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn from_wide(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    unsafe fn try_module(module: *mut c_void, origin: String) -> Result<Loaded, String> {
        let api = LuaApi::resolve(|sym| GetProcAddress(module, sym.as_ptr()))?;
        super::super::check_registry_index(GetProcAddress(module, c"xlua_get_registry_index".as_ptr()))?;
        let xlua_tocsobj_safe = to_csobj_fn(GetProcAddress(module, c"xlua_tocsobj_safe".as_ptr()));
        Ok(Loaded { api, origin, xlua_tocsobj_safe })
    }

    unsafe fn has(module: *mut c_void, sym: &std::ffi::CStr) -> bool {
        !GetProcAddress(module, sym.as_ptr()).is_null()
    }

    pub fn load(hint: Option<&str>) -> Result<Loaded, String> {
        let sethook = c"lua_sethook";
        let xlua_marker = c"xlua_get_lib_version";
        let mut names: Vec<&str> = Vec::new();
        if let Some(h) = hint.filter(|h| !h.is_empty()) {
            names.push(h);
        }
        names.extend(["xlua-cook.dll", "xlua.dll", "xlua"]);
        for name in &names {
            unsafe {
                let module = GetModuleHandleW(wide(name).as_ptr());
                if !module.is_null() && has(module, sethook) {
                    return try_module(module, (*name).to_owned());
                }
            }
        }

        // Enumerate all loaded modules in the process (handles renamed xlua DLLs).
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, GetCurrentProcessId());
            if !snap.is_null() && snap != INVALID_HANDLE_VALUE {
                let mut entry: ModuleEntry32W = std::mem::zeroed();
                entry.dw_size = std::mem::size_of::<ModuleEntry32W>() as u32;
                let mut fallback: Option<(*mut c_void, String)> = None;
                let mut ok = Module32FirstW(snap, &mut entry);
                while ok != 0 {
                    let module = entry.h_module;
                    if !module.is_null() && has(module, sethook) {
                        let path = from_wide(&entry.sz_exe_path);
                        let lower = path.to_ascii_lowercase();
                        if lower.contains("xlua") && has(module, xlua_marker) {
                            CloseHandle(snap);
                            return try_module(module, path);
                        }
                        if fallback.is_none() {
                            fallback = Some((module, path));
                        }
                    }
                    ok = Module32NextW(snap, &mut entry);
                }
                CloseHandle(snap);
                if let Some((module, path)) = fallback {
                    return try_module(module, path);
                }
            }

            // Last resort: main executable (statically linked Lua).
            let exe = GetModuleHandleW(std::ptr::null());
            if !exe.is_null() && has(exe, sethook) {
                return try_module(exe, "host.exe".into());
            }
        }

        Err(format!("Lua 5.4 API not found (tried: {}, loaded modules)", names.join(", ")))
    }
}

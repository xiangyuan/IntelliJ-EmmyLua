//! luadbg — Lua 5.4 debugger core for the EmmyLua IntelliJ plugin (Emmy protocol).
//!
//! Loaded as an editor-only native plugin in Unity next to xLua. It resolves the Lua API from
//! the already-loaded xlua module at runtime (no relinking of xlua), connects to the IDE
//! (`Tcp ( Debugger connect IDE )`, default 127.0.0.1:9966) and reconnects automatically.
//!
//! C API (see `unity/LuaDebugBridge.cs`):
//! * `luadbg_start(L, host, port, xlua_path_hint)` — attach the Play session's `lua_State`.
//! * `luadbg_poll()` — call every editor update on the main thread; applies hook changes.
//! * `luadbg_detach(L)` — before the state goes away / when leaving Play mode.
//! * `luadbg_break_here(L)` — pause at the next Lua line.
//! * `luadbg_last_error()`, `luadbg_version()`.

pub mod api;
pub mod breakpoints;
mod coroutine;
pub mod csobj;
mod eval;
mod hook;
mod logging;
pub mod proto;
mod session;
mod stepping;
mod variables;

use std::ffi::{c_char, c_int, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering::*;

use api::loader::Loaded;
use api::lua_State;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

unsafe fn opt_str<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        None
    } else {
        CStr::from_ptr(p).to_str().ok()
    }
}

fn start_impl(
    l: *mut lua_State,
    host: &str,
    port: u16,
    loader: impl FnOnce() -> Result<Loaded, String>,
) -> Result<(), String> {
    if l.is_null() {
        return Err("lua_State is null".into());
    }
    let s = session::init(loader, host, port)?;
    if s.broken.load(Acquire) {
        return Err("debugger disabled after a failed layout self-check".into());
    }
    unsafe {
        let v = (s.api.lua_version)(l);
        if (v - 504.0).abs() > 0.5 {
            return Err(format!("unsupported Lua version {v} (need 5.4)"));
        }
        s.attach(l);
    }
    Ok(())
}

fn guard<T>(default: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(default)
}

/// Attaches the debugger to `L`. Returns 0 on success, -1 on failure (see `luadbg_last_error`).
///
/// # Safety
/// `l` must be a live Lua 5.4 state owned by the calling (main) thread; strings may be null.
#[no_mangle]
pub unsafe extern "C" fn luadbg_start(
    l: *mut c_void,
    host: *const c_char,
    port: c_int,
    xlua_path_hint: *const c_char,
) -> c_int {
    guard(-1, || {
        let host = opt_str(host).filter(|h| !h.is_empty()).unwrap_or("127.0.0.1").to_owned();
        let port = if (1..=65535).contains(&port) { port as u16 } else { 9966 };
        let hint = opt_str(xlua_path_hint).map(str::to_owned);
        let loader = move || api::loader::load(hint.as_deref());
        match start_impl(l as *mut lua_State, &host, port, loader) {
            Ok(()) => 0,
            Err(e) => {
                logging::error(&e);
                -1
            }
        }
    })
}

/// Applies pending hook changes to the attached state. Call from the Lua (main) thread.
#[no_mangle]
pub extern "C" fn luadbg_poll() {
    guard((), || {
        if let Some(s) = session::get() {
            if s.hook_dirty.swap(false, AcqRel) {
                let l = s.main_l.load(Acquire);
                unsafe { s.sync_hook(l) };
            }
        }
    })
}

/// # Safety
/// `l` must be the previously attached state (still allocated).
#[no_mangle]
pub unsafe extern "C" fn luadbg_detach(l: *mut c_void) {
    guard((), || {
        if let Some(s) = session::get() {
            s.detach(l as *mut lua_State);
        }
    })
}

/// Pauses at the next executed Lua line (requires an IDE connection).
///
/// # Safety
/// `l` must be a live state owned by the calling thread.
#[no_mangle]
pub unsafe extern "C" fn luadbg_break_here(l: *mut c_void) {
    guard((), || {
        if let Some(s) = session::get() {
            s.pause_requested.store(true, Release);
            s.sync_hook(l as *mut lua_State);
        }
    })
}

/// Registers (or clears, if null) the Unity C# userdata reflection inspector callback.
///
/// # Safety
/// If `cb` is `Some`, the function pointer must remain valid until cleared via `None`.
#[no_mangle]
pub unsafe extern "C" fn luadbg_set_cs_inspector(cb: Option<csobj::CsInspectFn>) {
    guard((), || {
        csobj::set_inspector(cb);
    })
}

#[no_mangle]
pub extern "C" fn luadbg_last_error() -> *const c_char {
    logging::last_error_ptr()
}

#[no_mangle]
pub extern "C" fn luadbg_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}

/// Helpers for integration tests (statically linked vendored Lua).
#[cfg(feature = "test-lua")]
pub mod testing {
    use super::*;

    pub fn start_linked(l: *mut lua_State, host: &str, port: u16) -> Result<(), String> {
        start_linked_with_csobj(l, host, port, None)
    }

    pub fn start_linked_with_csobj(
        l: *mut lua_State,
        host: &str,
        port: u16,
        xlua_tocsobj_safe: Option<api::XluaToCsObjSafeFn>,
    ) -> Result<(), String> {
        start_impl(l, host, port, || {
            Ok(Loaded {
                api: api::linked::api(),
                origin: "statically linked (test)".into(),
                xlua_tocsobj_safe,
            })
        })
    }

    pub fn is_active() -> bool {
        session::get().map_or(false, |s| s.active.load(Acquire))
    }

    pub fn is_connected() -> bool {
        session::get().map_or(false, |s| s.is_connected())
    }

    pub fn hook_mask(l: *mut lua_State) -> c_int {
        session::get().map_or(0, |s| unsafe { (s.api.lua_gethookmask)(l) })
    }

    pub fn breakpoint_count() -> usize {
        session::get().map_or(0, |s| s.snapshot().bps.len())
    }

    pub fn self_check_passed() -> bool {
        session::get().map_or(false, |s| s.self_checked.load(Acquire) && !s.broken.load(Acquire))
    }
}

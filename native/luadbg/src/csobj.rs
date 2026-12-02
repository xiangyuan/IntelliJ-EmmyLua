//! Optional host callback for inspecting xLua C# objects via reflection on Unity's main thread.
//!
//! `LuaDebugBridge.cs` registers a `[MonoPInvokeCallback]` function with `luadbg_set_cs_inspector`.
//! When paused in a Lua hook (which already runs on Unity's main thread), `variables.rs` asks the
//! callback for a summary or reflected member list of any userdata whose xLua object ID is known
//! (`xlua_tocsobj_safe(L, idx) >= 0`), and clears temporary nested handles when execution resumes.

#![allow(non_snake_case)]

use std::ffi::c_int;
use std::sync::atomic::{AtomicUsize, Ordering::*};

use serde::Deserialize;

/// Callback registered by Unity's C# bridge:
/// * `mode = 0`: summarize xLua object `id` (`xlua_tocsobj_safe` id)
/// * `mode = 1`: expand xLua object `id` (fields, safe properties, collection items)
/// * `mode = 2`: expand nested C# handle `id` (assigned by an earlier `mode = 1`/`2` response)
/// * `mode = -1`: release all nested C# handles (called when leaving pause)
///
/// Returns UTF-8 JSON byte length (`>= 0`). If the return value exceeds `out_cap`, the caller
/// allocates a buffer of that size and calls again. `< 0` indicates object not found / error.
pub type CsInspectFn = unsafe extern "C" fn(mode: c_int, id: c_int, out_buf: *mut u8, out_cap: c_int) -> c_int;

pub const MODE_RELEASE: c_int = -1;
pub const MODE_SUMMARIZE_XLUA: c_int = 0;
pub const MODE_EXPAND_XLUA: c_int = 1;
pub const MODE_EXPAND_HANDLE: c_int = 2;

const INITIAL_CAP: usize = 8192;
const MAX_CAP: usize = 2 * 1024 * 1024;

static INSPECTOR: AtomicUsize = AtomicUsize::new(0);

pub fn set_inspector(cb: Option<CsInspectFn>) {
    let addr = cb.map_or(0, |f| f as usize);
    INSPECTOR.store(addr, Release);
}

pub fn has_inspector() -> bool {
    INSPECTOR.load(Acquire) != 0
}

fn get_inspector() -> Option<CsInspectFn> {
    let addr = INSPECTOR.load(Acquire);
    if addr == 0 {
        None
    } else {
        // SAFETY: only ever written by `set_inspector` from a valid `CsInspectFn`.
        Some(unsafe { std::mem::transmute::<usize, CsInspectFn>(addr) })
    }
}

#[derive(Debug, Deserialize)]
pub struct CsMember {
    pub name: String,
    #[serde(default)]
    pub nameType: i32,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub valueType: i32,
    #[serde(default)]
    pub valueTypeName: String,
    #[serde(default)]
    pub csHandle: i32,
}

#[derive(Debug, Deserialize)]
pub struct CsInspectResult {
    #[serde(default)]
    pub typeName: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub children: Vec<CsMember>,
}

/// Calls the registered C# inspector callback and parses its JSON response.
pub fn query(mode: c_int, id: i32) -> Option<CsInspectResult> {
    let cb = get_inspector()?;
    let mut buf = vec![0u8; INITIAL_CAP];
    let n = unsafe { cb(mode, id as c_int, buf.as_mut_ptr(), buf.len() as c_int) };
    if n < 0 {
        return None;
    }
    let needed = n as usize;
    let slice = if needed <= buf.len() {
        &buf[..needed]
    } else if needed <= MAX_CAP {
        buf.resize(needed, 0);
        let n2 = unsafe { cb(mode, id as c_int, buf.as_mut_ptr(), buf.len() as c_int) };
        if n2 < 0 || (n2 as usize) > buf.len() {
            return None;
        }
        &buf[..n2 as usize]
    } else {
        return None;
    };
    serde_json::from_slice(slice).ok()
}

/// Releases any temporary nested C# object handles held by the inspector during a pause.
pub fn release_all() {
    if let Some(cb) = get_inspector() {
        unsafe {
            let _ = cb(MODE_RELEASE, 0, std::ptr::null_mut(), 0);
        }
    }
}

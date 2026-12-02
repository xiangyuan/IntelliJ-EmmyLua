//! Coroutine hook propagation and step transfer (plan §5).
//!
//! Lua 5.4 copies a thread's hook on `lua_newthread`, so coroutines created *after* the debugger
//! activates inherit the hook automatically. Coroutines created *before* connecting (or while no
//! breakpoints were set) would otherwise run unhooked. We wrap `coroutine.resume` and
//! `coroutine.wrap` once per `lua_State` so that:
//!
//! 1. Before resuming `co`, we synchronise `co`'s hook mask to match the current session state.
//! 2. After `co` yields or finishes back to its resumer, if the user was stepping Over/Out inside
//!    `co`, we transfer the step to the resumer so execution stops on the resumer's next line.
//!
//! The Lua wrapper runs in chunk `=(luadbg)` (hidden from stack traces and skipped by the hook).
//! When no IDE has ever connected, `before_resume` / `after_resume` return after one atomic load.

use std::ffi::c_int;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering::*;

use crate::api::*;
use crate::variables::{brief, INTERNAL_CHUNK};
use crate::{hook, logging, session};

/// Registry key marking a `lua_State` whose `coroutine` table has already been wrapped.
static WRAPPED_KEY: u8 = 0;

/// Small Lua wrapper preserving multiple return values (including embedded nils) via tail calls,
/// with zero per-call table allocations.
const WRAPPER_LUA: &str = r#"
local orig_resume, orig_create, orig_close, before, after, error_fn, type_fn = ...

local function finish(co, ...)
    after(co)
    return ...
end

local function resume(co, ...)
    before(co)
    return finish(co, orig_resume(co, ...))
end

local function finish_wrap(co, ok, ...)
    after(co)
    if not ok then
        if orig_close then orig_close(co) end
        local err = ...
        if type_fn(err) == "string" then
            error_fn(err, 2)
        else
            error_fn(err, 0)
        end
    end
    return ...
end

local function wrap(f)
    local co = orig_create(f)
    return function(...)
        before(co)
        return finish_wrap(co, orig_resume(co, ...))
    end
end

return resume, wrap
"#;

/// Wraps `coroutine.resume` and `coroutine.wrap` in `l` (idempotent per Lua universe).
///
/// # Safety
/// `l` must be a live `lua_State` owned by the calling thread.
pub unsafe fn install(api: &LuaApi, l: *mut lua_State) {
    let base = (api.lua_gettop)(l);
    if (api.lua_checkstack)(l, 16) == 0 {
        return;
    }

    let key = &WRAPPED_KEY as *const u8 as VoidPtr;
    if (api.lua_rawgetp)(l, LUA_REGISTRYINDEX, key) == LUA_TBOOLEAN
        && (api.lua_toboolean)(l, -1) != 0
    {
        (api.lua_settop)(l, base);
        return;
    }
    api.pop(l, 1);

    // _G.coroutine
    if (api.lua_rawgeti)(l, LUA_REGISTRYINDEX, LUA_RIDX_GLOBALS) != LUA_TTABLE {
        (api.lua_settop)(l, base);
        return;
    }
    let globals = (api.lua_gettop)(l);
    if api.raw_get_str(l, globals, "coroutine") != LUA_TTABLE {
        (api.lua_settop)(l, base);
        return;
    }
    let coro = (api.lua_gettop)(l);

    if api.raw_get_str(l, coro, "resume") != LUA_TFUNCTION
        || api.raw_get_str(l, coro, "create") != LUA_TFUNCTION
    {
        (api.lua_settop)(l, base);
        return;
    }
    let orig_resume = (api.lua_gettop)(l) - 1;
    let orig_create = (api.lua_gettop)(l);
    let _ = api.raw_get_str(l, coro, "close"); // optional in 5.4, may be nil
    let orig_close = (api.lua_gettop)(l);

    if api.raw_get_str(l, globals, "error") != LUA_TFUNCTION
        || api.raw_get_str(l, globals, "type") != LUA_TFUNCTION
    {
        (api.lua_settop)(l, base);
        return;
    }
    let error_fn = (api.lua_gettop)(l) - 1;
    let type_fn = (api.lua_gettop)(l);

    // Compile the wrapper under INTERNAL_CHUNK ("=(luadbg)") so the hook and stack traces skip it.
    let chunk_name = std::ffi::CString::new(INTERNAL_CHUNK).expect("internal chunk");
    if api.load(l, WRAPPER_LUA, &chunk_name) != LUA_OK {
        logging::warn(&format!("failed to compile coroutine wrapper: {}", brief(api, l, -1)));
        (api.lua_settop)(l, base);
        return;
    }
    (api.lua_pushvalue)(l, orig_resume);
    (api.lua_pushvalue)(l, orig_create);
    (api.lua_pushvalue)(l, orig_close);
    (api.lua_pushcclosure)(l, Some(before_resume), 0);
    (api.lua_pushcclosure)(l, Some(after_resume), 0);
    (api.lua_pushvalue)(l, error_fn);
    (api.lua_pushvalue)(l, type_fn);

    if api.pcall(l, 7, 2) != LUA_OK {
        logging::warn(&format!("failed to install coroutine wrapper: {}", brief(api, l, -1)));
        (api.lua_settop)(l, base);
        return;
    }
    // stack top: new_resume (-2), new_wrap (-1)
    api.raw_set_str(l, coro, "wrap");
    api.raw_set_str(l, coro, "resume");

    (api.lua_pushboolean)(l, 1);
    (api.lua_rawsetp)(l, LUA_REGISTRYINDEX, key);
    (api.lua_settop)(l, base);
}

unsafe extern "C" fn before_resume(l: *mut lua_State) -> c_int {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(s) = session::get() else { return };
        if !s.ever_hooked.load(Acquire) && !s.active.load(Acquire) {
            return;
        }
        let co = (s.api.lua_tothread)(l, 1);
        if !co.is_null() {
            hook::sync_thread(s, co);
        }
    }));
    0
}

unsafe extern "C" fn after_resume(l: *mut lua_State) -> c_int {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(s) = session::get() else { return };
        if !s.step_active.load(Acquire) {
            return;
        }
        let co = (s.api.lua_tothread)(l, 1);
        if co.is_null() {
            return;
        }
        if let Some(next) = s.step().and_then(|st| st.transfer_on_return(co, l)) {
            s.set_step(Some(next));
            hook::sync_thread(s, l);
        }
    }));
    0
}

//! Hand-written Lua 5.4 C API types, matching the target xLua headers
//! (Lua 5.4.1, `LUA_IDSIZE = 120`).
//!
//! The layout of [`lua_Debug`] is checked three ways:
//! 1. compile-time asserts below (offsets verified against the target xLua binaries),
//! 2. a C probe compiled from the real headers (`tests/c/layout.c`, test-lua feature),
//! 3. a runtime self-check on the first hook event (see `hook.rs`).
#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{c_char, c_int, c_void};

/// Target xLua build configures `LUA_IDSIZE 120` (upstream Lua default is 60).
pub const LUA_IDSIZE: usize = 120;

#[repr(C)]
pub struct lua_State {
    _private: [u8; 0],
}

#[repr(C)]
pub struct lua_Debug {
    pub event: c_int,
    pub name: *const c_char,
    pub namewhat: *const c_char,
    pub what: *const c_char,
    pub source: *const c_char,
    pub srclen: usize,
    pub currentline: c_int,
    pub linedefined: c_int,
    pub lastlinedefined: c_int,
    pub nups: u8,
    pub nparams: u8,
    pub isvararg: c_char,
    pub istailcall: c_char,
    pub ftransfer: u16,
    pub ntransfer: u16,
    pub short_src: [c_char; LUA_IDSIZE],
    /* private part */
    pub i_ci: *mut c_void,
}

impl lua_Debug {
    pub fn zeroed() -> Self {
        // SAFETY: plain C struct; all-zero is a valid (empty) value.
        unsafe { std::mem::zeroed() }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::offset_of!(lua_Debug, srclen) == 40);
    assert!(std::mem::offset_of!(lua_Debug, currentline) == 48);
    assert!(std::mem::offset_of!(lua_Debug, short_src) == 68);
    assert!(std::mem::offset_of!(lua_Debug, i_ci) == 192);
    assert!(std::mem::size_of::<lua_Debug>() == 200);
};

pub type lua_Number = f64;
pub type lua_Integer = i64;
pub type lua_KContext = isize;
pub type lua_Hook = Option<unsafe extern "C" fn(*mut lua_State, *mut lua_Debug)>;
pub type lua_CFunction = Option<unsafe extern "C" fn(*mut lua_State) -> c_int>;
pub type lua_KFunction = Option<unsafe extern "C" fn(*mut lua_State, c_int, lua_KContext) -> c_int>;

pub type VoidPtr = *const c_void;

// hook events / masks
pub const LUA_HOOKCALL: c_int = 0;
pub const LUA_HOOKRET: c_int = 1;
pub const LUA_HOOKLINE: c_int = 2;
pub const LUA_HOOKCOUNT: c_int = 3;
pub const LUA_HOOKTAILCALL: c_int = 4;

pub const LUA_MASKCALL: c_int = 1 << LUA_HOOKCALL;
pub const LUA_MASKRET: c_int = 1 << LUA_HOOKRET;
pub const LUA_MASKLINE: c_int = 1 << LUA_HOOKLINE;
pub const LUA_MASKCOUNT: c_int = 1 << LUA_HOOKCOUNT;

// basic types
pub const LUA_TNONE: c_int = -1;
pub const LUA_TNIL: c_int = 0;
pub const LUA_TBOOLEAN: c_int = 1;
pub const LUA_TLIGHTUSERDATA: c_int = 2;
pub const LUA_TNUMBER: c_int = 3;
pub const LUA_TSTRING: c_int = 4;
pub const LUA_TTABLE: c_int = 5;
pub const LUA_TFUNCTION: c_int = 6;
pub const LUA_TUSERDATA: c_int = 7;
pub const LUA_TTHREAD: c_int = 8;

pub const LUA_OK: c_int = 0;
pub const LUA_MULTRET: c_int = -1;

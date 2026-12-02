//! Lua C API access through a table of function pointers.
//!
//! The shipped plugin never links Lua: [`loader::load`] resolves every function from the
//! xlua module that Unity already loaded. With the `test-lua` feature, [`linked::api`] builds
//! the same table from the statically linked vendored Lua instead.

pub mod loader;
pub mod types;

use std::ffi::{c_char, c_int, c_void, CStr};
pub use types::*;

macro_rules! lua_api {
    ($( fn $name:ident ( $($arg:ident : $ty:ty),* $(,)? ) $(-> $ret:ty)? ; )*) => {
        /// Function pointer table for the subset of the Lua C API the debugger uses.
        #[allow(non_snake_case)]
        pub struct LuaApi {
            $( pub $name: unsafe extern "C" fn($($ty),*) $(-> $ret)?, )*
        }

        impl LuaApi {
            /// Builds the table by asking `resolve` for each symbol. Fails on the first missing one.
            ///
            /// # Safety
            /// Every non-null pointer returned by `resolve` must point to the Lua 5.4 function of
            /// that name, with the documented C signature.
            pub unsafe fn resolve(
                mut resolve: impl FnMut(&CStr) -> *mut c_void,
            ) -> Result<Self, String> {
                Ok(LuaApi {
                    $( $name: {
                        let sym = CStr::from_bytes_with_nul(concat!(stringify!($name), "\0").as_bytes())
                            .expect("symbol name");
                        let p = resolve(sym);
                        if p.is_null() {
                            return Err(format!("missing Lua API symbol `{}`", stringify!($name)));
                        }
                        std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($ty),*) $(-> $ret)?>(p)
                    }, )*
                })
            }
        }

        /// Statically linked API (vendored Lua), used by tests.
        #[cfg(feature = "test-lua")]
        pub mod linked {
            #[allow(unused_imports)]
            use super::*;
            extern "C" {
                $( pub fn $name($($arg: $ty),*) $(-> $ret)?; )*
            }
            pub fn api() -> LuaApi {
                LuaApi { $( $name: $name, )* }
            }
        }
    };
}

lua_api! {
    fn lua_version(L: *mut lua_State) -> lua_Number;
    fn lua_sethook(L: *mut lua_State, f: lua_Hook, mask: c_int, count: c_int);
    fn lua_gethook(L: *mut lua_State) -> lua_Hook;
    fn lua_gethookmask(L: *mut lua_State) -> c_int;
    fn lua_getstack(L: *mut lua_State, level: c_int, ar: *mut lua_Debug) -> c_int;
    fn lua_getinfo(L: *mut lua_State, what: *const c_char, ar: *mut lua_Debug) -> c_int;
    fn lua_getlocal(L: *mut lua_State, ar: *const lua_Debug, n: c_int) -> *const c_char;
    fn lua_getupvalue(L: *mut lua_State, funcindex: c_int, n: c_int) -> *const c_char;
    fn lua_gettop(L: *mut lua_State) -> c_int;
    fn lua_settop(L: *mut lua_State, idx: c_int);
    fn lua_pushvalue(L: *mut lua_State, idx: c_int);
    fn lua_type(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_typename(L: *mut lua_State, tp: c_int) -> *const c_char;
    fn lua_tolstring(L: *mut lua_State, idx: c_int, len: *mut usize) -> *const c_char;
    fn lua_toboolean(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_topointer(L: *mut lua_State, idx: c_int) -> VoidPtr;
    // --- P1: evaluation, table expansion, value cache
    fn lua_checkstack(L: *mut lua_State, n: c_int) -> c_int;
    fn lua_absindex(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_rotate(L: *mut lua_State, idx: c_int, n: c_int);
    fn lua_pcallk(L: *mut lua_State, nargs: c_int, nresults: c_int, errfunc: c_int, ctx: lua_KContext, k: lua_KFunction) -> c_int;
    fn luaL_loadbufferx(L: *mut lua_State, buff: *const c_char, sz: usize, name: *const c_char, mode: *const c_char) -> c_int;
    fn lua_next(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_rawget(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_rawgeti(L: *mut lua_State, idx: c_int, n: lua_Integer) -> c_int;
    fn lua_rawgetp(L: *mut lua_State, idx: c_int, p: VoidPtr) -> c_int;
    fn lua_rawset(L: *mut lua_State, idx: c_int);
    fn lua_rawseti(L: *mut lua_State, idx: c_int, n: lua_Integer);
    fn lua_rawsetp(L: *mut lua_State, idx: c_int, p: VoidPtr);
    fn lua_rawlen(L: *mut lua_State, idx: c_int) -> u64;
    fn lua_createtable(L: *mut lua_State, narr: c_int, nrec: c_int);
    fn lua_getmetatable(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_setmetatable(L: *mut lua_State, idx: c_int) -> c_int;
    fn lua_setupvalue(L: *mut lua_State, funcindex: c_int, n: c_int) -> *const c_char;
    fn lua_pushnil(L: *mut lua_State);
    fn lua_pushboolean(L: *mut lua_State, b: c_int);
    fn lua_pushinteger(L: *mut lua_State, n: lua_Integer);
    fn lua_pushnumber(L: *mut lua_State, n: lua_Number);
    fn lua_pushlstring(L: *mut lua_State, s: *const c_char, len: usize) -> *const c_char;
    fn lua_pushcclosure(L: *mut lua_State, f: lua_CFunction, n: c_int);
    fn lua_tothread(L: *mut lua_State, idx: c_int) -> *mut lua_State;
    fn lua_isinteger(L: *mut lua_State, idx: c_int) -> c_int;
    // --- P4: setValue, userdata inspection
    fn lua_setlocal(L: *mut lua_State, ar: *const lua_Debug, n: c_int) -> *const c_char;
    fn lua_touserdata(L: *mut lua_State, idx: c_int) -> *mut c_void;
}

/// Optional `xlua_tocsobj_safe(L, idx) -> int` symbol from xLua (`-1` if not a C# object).
pub type XluaToCsObjSafeFn = unsafe extern "C" fn(*mut lua_State, c_int) -> c_int;

/// `LUA_REGISTRYINDEX` for `LUAI_MAXSTACK = 1000000` (verified against `xlua_get_registry_index`).
pub const LUA_REGISTRYINDEX: c_int = -1_000_000 - 1000;
pub const LUA_RIDX_GLOBALS: lua_Integer = 2;

impl LuaApi {
    /// `lua_pop(L, n)`
    #[inline]
    pub unsafe fn pop(&self, l: *mut lua_State, n: c_int) {
        (self.lua_settop)(l, -n - 1)
    }

    /// `lua_insert(L, idx)`
    #[inline]
    pub unsafe fn insert(&self, l: *mut lua_State, idx: c_int) {
        (self.lua_rotate)(l, idx, 1)
    }

    #[inline]
    pub unsafe fn push_str(&self, l: *mut lua_State, s: &str) {
        (self.lua_pushlstring)(l, s.as_ptr() as *const c_char, s.len());
    }

    /// `t[k] = v` for the table at `t` (raw, string key); pops the value.
    pub unsafe fn raw_set_str(&self, l: *mut lua_State, t: c_int, k: &str) {
        let t = (self.lua_absindex)(l, t);
        self.push_str(l, k);
        self.insert(l, -2);
        (self.lua_rawset)(l, t);
    }

    /// Pushes `t[k]` (raw, string key) and returns its type.
    pub unsafe fn raw_get_str(&self, l: *mut lua_State, t: c_int, k: &str) -> c_int {
        let t = (self.lua_absindex)(l, t);
        self.push_str(l, k);
        (self.lua_rawget)(l, t)
    }

    /// Compiles `code` as a text chunk named `name` (pushes the function or an error message).
    pub unsafe fn load(&self, l: *mut lua_State, code: &str, name: &CStr) -> c_int {
        (self.luaL_loadbufferx)(l, code.as_ptr() as *const c_char, code.len(), name.as_ptr(), c"t".as_ptr())
    }

    /// `lua_pcall(L, nargs, nresults, 0)`
    pub unsafe fn pcall(&self, l: *mut lua_State, nargs: c_int, nresults: c_int) -> c_int {
        (self.lua_pcallk)(l, nargs, nresults, 0, 0, None)
    }
}

/// Checks the optional `xlua_get_registry_index` export against [`LUA_REGISTRYINDEX`].
pub fn check_registry_index(f: *mut c_void) -> Result<(), String> {
    if f.is_null() {
        return Ok(());
    }
    let get: unsafe extern "C" fn() -> c_int = unsafe { std::mem::transmute(f) };
    let v = unsafe { get() };
    if v == LUA_REGISTRYINDEX {
        Ok(())
    } else {
        Err(format!("unexpected LUA_REGISTRYINDEX {v} (expected {LUA_REGISTRYINDEX})"))
    }
}

// SAFETY: the table only holds plain function pointers.
unsafe impl Send for LuaApi {}
unsafe impl Sync for LuaApi {}

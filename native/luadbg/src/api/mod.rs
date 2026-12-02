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
}

impl LuaApi {
    /// `lua_pop(L, n)`
    #[inline]
    pub unsafe fn pop(&self, l: *mut lua_State, n: c_int) {
        (self.lua_settop)(l, -n - 1)
    }
}

// SAFETY: the table only holds plain function pointers.
unsafe impl Send for LuaApi {}
unsafe impl Sync for LuaApi {}

//! Stack frames and variable rendering for `BreakNotify`.

use std::ffi::{c_char, c_int, CStr};

use crate::api::*;
use crate::breakpoints::{display_path, normalize, BreakpointSet};
use crate::proto::{Stack, VariableValue};

const MAX_LEVELS: c_int = 200;
const MAX_LOCALS: c_int = 250;
const MAX_STRING: usize = 4096;

unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

/// Builds all frames of `l`. `top_file`: absolute path of the breakpoint that was hit, used for
/// frame 0 so the IDE maps it to exactly that breakpoint.
///
/// # Safety
/// `l` must be the live `lua_State` currently stopped in the hook on this thread.
pub unsafe fn build_stacks(
    api: &LuaApi,
    l: *mut lua_State,
    snap: &BreakpointSet,
    top_file: Option<&str>,
) -> Vec<Stack> {
    let mut stacks = Vec::new();
    for level in 0..MAX_LEVELS {
        let mut d = lua_Debug::zeroed();
        if (api.lua_getstack)(l, level, &mut d) == 0 {
            break;
        }
        if (api.lua_getinfo)(l, c"nSl".as_ptr(), &mut d) == 0 {
            continue;
        }
        let what = cstr(d.what);
        let is_c = what == "C";
        let source = if d.source.is_null() {
            String::new()
        } else {
            String::from_utf8_lossy(std::slice::from_raw_parts(d.source as *const u8, d.srclen))
                .into_owned()
        };

        let file = if is_c {
            "[C]".to_owned()
        } else if let (0, Some(f)) = (level, top_file) {
            f.to_owned()
        } else {
            let segs = normalize(&source, &snap.exts);
            snap.resolve_file(&segs)
                .map(str::to_owned)
                .unwrap_or_else(|| display_path(&source, &snap.exts))
        };

        let name = cstr(d.name);
        let function_name = if !name.is_empty() {
            name
        } else if what == "main" {
            "main chunk".to_owned()
        } else {
            format!("function<{}:{}>", display_path(&source, &snap.exts), d.linedefined)
        };

        let (locals, upvalues) = if is_c {
            (Vec::new(), Vec::new())
        } else {
            (collect_locals(api, l, &d), collect_upvalues(api, l, &mut d))
        };

        stacks.push(Stack {
            file,
            line: if is_c { -1 } else { d.currentline },
            functionName: function_name,
            level,
            localVariables: locals,
            upvalueVariables: upvalues,
        });
    }
    stacks
}

unsafe fn collect_locals(api: &LuaApi, l: *mut lua_State, d: &lua_Debug) -> Vec<VariableValue> {
    let top = (api.lua_gettop)(l);
    let mut out = Vec::new();
    for n in 1..=MAX_LOCALS {
        let p = (api.lua_getlocal)(l, d, n);
        if p.is_null() {
            break;
        }
        let name = cstr(p);
        if !name.starts_with('(') {
            out.push(describe(api, l, -1, name));
        }
        api.pop(l, 1);
    }
    (api.lua_settop)(l, top);
    out
}

unsafe fn collect_upvalues(api: &LuaApi, l: *mut lua_State, d: &mut lua_Debug) -> Vec<VariableValue> {
    let top = (api.lua_gettop)(l);
    let mut out = Vec::new();
    if (api.lua_getinfo)(l, c"f".as_ptr(), d) != 0 {
        let func = (api.lua_gettop)(l);
        for n in 1..=255 {
            let p = (api.lua_getupvalue)(l, func, n);
            if p.is_null() {
                break;
            }
            let name = cstr(p);
            if !name.is_empty() && name != "_ENV" {
                out.push(describe(api, l, -1, name));
            }
            api.pop(l, 1);
        }
    }
    (api.lua_settop)(l, top);
    out
}

/// Renders the value at `idx` without invoking metamethods.
///
/// # Safety
/// `idx` must be a valid stack index of `l`.
pub unsafe fn describe(api: &LuaApi, l: *mut lua_State, idx: c_int, name: String) -> VariableValue {
    let t = (api.lua_type)(l, idx);
    let type_name = cstr((api.lua_typename)(l, t));
    let value = match t {
        LUA_TNIL => "nil".to_owned(),
        LUA_TBOOLEAN => if (api.lua_toboolean)(l, idx) != 0 { "true" } else { "false" }.to_owned(),
        LUA_TNUMBER => {
            // lua_tolstring converts in place: convert a copy
            (api.lua_pushvalue)(l, idx);
            let s = to_string(api, l, -1);
            api.pop(l, 1);
            s
        }
        LUA_TSTRING => to_string(api, l, idx),
        _ => format!("{}: {:p}", type_name, (api.lua_topointer)(l, idx)),
    };
    VariableValue {
        name,
        nameType: LUA_TSTRING,
        value,
        valueType: t,
        valueTypeName: type_name,
        cacheId: 0,
        children: None,
    }
}

unsafe fn to_string(api: &LuaApi, l: *mut lua_State, idx: c_int) -> String {
    let mut len = 0usize;
    let p = (api.lua_tolstring)(l, idx, &mut len);
    if p.is_null() {
        return String::new();
    }
    let bytes = std::slice::from_raw_parts(p as *const u8, len);
    if bytes.len() > MAX_STRING {
        let mut s = String::from_utf8_lossy(&bytes[..MAX_STRING]).into_owned();
        s.push('…');
        s
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

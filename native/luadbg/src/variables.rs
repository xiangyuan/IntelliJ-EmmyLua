//! Stack frames and variable rendering (`BreakNotify`, `EvalRsp`).
//!
//! Values are rendered without invoking metamethods (no `__tostring` / `__index` / `__pairs`),
//! so inspecting can never run user code or raise errors. Tables and userdata get a `cacheId`:
//! the value is anchored in a registry table for the duration of the pause, and the IDE expands it
//! later with `EvalReq { cacheId }` (see `TableXValue.computeChildren`), independent of how the
//! expression path would have to be spelled (non-string keys, metatables, varargs …).

use std::collections::HashMap;
use std::ffi::{c_char, c_int, CStr};

use crate::api::*;
use crate::breakpoints::{display_path, normalize, BreakpointSet};
use crate::csobj;
use crate::proto::{Stack, VariableValue};

const MAX_LEVELS: c_int = 200;
const MAX_LOCALS: c_int = 250;
const MAX_STRING: usize = 4096;
/// Children listed per table; the rest is summarised in one placeholder entry.
pub const MAX_CHILDREN: usize = 1000;
/// Chunk name of luadbg's own Lua helpers (coroutine wrappers); hidden from stacks and stepping.
pub const INTERNAL_CHUNK: &str = "=(luadbg)";

/// Address used as the registry key of the per-pause value cache.
static CACHE_KEY: u8 = 0;

pub unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

pub unsafe fn source_of(d: &lua_Debug) -> String {
    if d.source.is_null() {
        String::new()
    } else {
        String::from_utf8_lossy(std::slice::from_raw_parts(d.source as *const u8, d.srclen)).into_owned()
    }
}

/// Values handed out with a `cacheId` during one pause. Cleared when execution resumes.
pub struct ValueCache {
    next: i32,
    /// Maps a `cacheId` to a nested C# handle owned by the Unity `CsInspectFn` callback.
    cs_handles: HashMap<i32, i32>,
}

impl ValueCache {
    /// Starts a fresh cache (drops whatever a previous pause left behind).
    pub unsafe fn new(api: &LuaApi, l: *mut lua_State) -> Self {
        Self::clear(api, l);
        Self { next: 1, cs_handles: HashMap::new() }
    }

    fn key() -> VoidPtr {
        &CACHE_KEY as *const u8 as VoidPtr
    }

    pub unsafe fn clear(api: &LuaApi, l: *mut lua_State) {
        csobj::release_all();
        if (api.lua_checkstack)(l, 2) == 0 {
            return;
        }
        (api.lua_pushnil)(l);
        (api.lua_rawsetp)(l, LUA_REGISTRYINDEX, Self::key());
    }

    /// Anchors the Lua value at `idx` and returns its id.
    pub unsafe fn store(&mut self, api: &LuaApi, l: *mut lua_State, idx: c_int) -> i32 {
        if (api.lua_checkstack)(l, 3) == 0 {
            return 0;
        }
        let idx = (api.lua_absindex)(l, idx);
        if (api.lua_rawgetp)(l, LUA_REGISTRYINDEX, Self::key()) != LUA_TTABLE {
            api.pop(l, 1);
            (api.lua_createtable)(l, 64, 0);
            (api.lua_pushvalue)(l, -1);
            (api.lua_rawsetp)(l, LUA_REGISTRYINDEX, Self::key());
        }
        let id = self.next;
        self.next += 1;
        (api.lua_pushvalue)(l, idx);
        (api.lua_rawseti)(l, -2, id as lua_Integer);
        api.pop(l, 1);
        id
    }

    /// Registers a nested C# object handle owned by the C# inspector and returns a `cacheId`.
    pub fn store_cs_handle(&mut self, cs_handle: i32) -> i32 {
        if cs_handle <= 0 {
            return 0;
        }
        let id = self.next;
        self.next += 1;
        self.cs_handles.insert(id, cs_handle);
        id
    }

    /// Returns the nested C# object handle if `id` refers to one.
    pub fn cs_handle(&self, id: i32) -> Option<i32> {
        self.cs_handles.get(&id).copied()
    }

    /// Pushes the Lua value with `id`; returns false (and pushes nothing) if it is unknown.
    pub unsafe fn push(&self, api: &LuaApi, l: *mut lua_State, id: i32) -> bool {
        if id <= 0 || self.cs_handles.contains_key(&id) || (api.lua_checkstack)(l, 3) == 0 {
            return false;
        }
        if (api.lua_rawgetp)(l, LUA_REGISTRYINDEX, Self::key()) != LUA_TTABLE {
            api.pop(l, 1);
            return false;
        }
        let t = (api.lua_rawgeti)(l, -1, id as lua_Integer);
        api.insert(l, -2);
        api.pop(l, 1);
        if t == LUA_TNIL {
            api.pop(l, 1);
            return false;
        }
        true
    }
}

/// Builds all frames of `l`. `top_file`: absolute path of the breakpoint that was hit, used for
/// frame 0 so the IDE maps it to exactly that breakpoint.
///
/// # Safety
/// `l` must be the live `lua_State` currently stopped in the hook on this thread.
pub unsafe fn build_stacks(
    api: &LuaApi,
    xlua_tocsobj: Option<XluaToCsObjSafeFn>,
    l: *mut lua_State,
    snap: &BreakpointSet,
    top_file: Option<&str>,
    cache: &mut ValueCache,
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
        let source = source_of(&d);
        if source == INTERNAL_CHUNK {
            continue;
        }

        let (file, resolved_file) = if is_c {
            ("[C]".to_owned(), None)
        } else if let (true, Some(f)) = (stacks.is_empty(), top_file) {
            (f.to_owned(), Some(f.to_owned()))
        } else {
            let segs = normalize(&source, &snap.exts);
            match snap.resolve_file(&segs) {
                Some(f) => (f.to_owned(), Some(f.to_owned())),
                None => (display_path(&source, &snap.exts), None),
            }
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
            (
                collect_locals(api, xlua_tocsobj, l, &d, cache),
                collect_upvalues(api, xlua_tocsobj, l, &mut d, cache),
            )
        };

        stacks.push(Stack {
            file,
            line: if is_c { -1 } else { d.currentline },
            functionName: function_name,
            level,
            localVariables: locals,
            upvalueVariables: upvalues,
            resolvedFile: resolved_file,
        });
    }
    stacks
}

unsafe fn collect_locals(
    api: &LuaApi,
    xlua_tocsobj: Option<XluaToCsObjSafeFn>,
    l: *mut lua_State,
    d: &lua_Debug,
    cache: &mut ValueCache,
) -> Vec<VariableValue> {
    let top = (api.lua_gettop)(l);
    let mut out: Vec<VariableValue> = Vec::new();
    if (api.lua_checkstack)(l, 8) == 0 {
        return out;
    }
    for n in 1..=MAX_LOCALS {
        let p = (api.lua_getlocal)(l, d, n);
        if p.is_null() {
            break;
        }
        let name = cstr(p);
        if !name.starts_with('(') {
            // an inner block's local shadows an outer one with the same name
            out.retain(|v| v.name != name);
            out.push(describe(api, xlua_tocsobj, l, -1, name, LUA_TSTRING, 0, cache));
        }
        api.pop(l, 1);
    }
    (api.lua_settop)(l, top);
    out
}

unsafe fn collect_upvalues(
    api: &LuaApi,
    xlua_tocsobj: Option<XluaToCsObjSafeFn>,
    l: *mut lua_State,
    d: &mut lua_Debug,
    cache: &mut ValueCache,
) -> Vec<VariableValue> {
    let top = (api.lua_gettop)(l);
    let mut out = Vec::new();
    if (api.lua_checkstack)(l, 8) != 0 && (api.lua_getinfo)(l, c"f".as_ptr(), d) != 0 {
        let func = (api.lua_gettop)(l);
        for n in 1..=255 {
            let p = (api.lua_getupvalue)(l, func, n);
            if p.is_null() {
                break;
            }
            let name = cstr(p);
            if !name.is_empty() && name != "_ENV" {
                out.push(describe(api, xlua_tocsobj, l, -1, name, LUA_TSTRING, 0, cache));
            }
            api.pop(l, 1);
        }
    }
    (api.lua_settop)(l, top);
    out
}

/// Converts reflected C# members into `VariableValue` nodes, registering nested C# handles.
fn convert_cs_children(members: Vec<csobj::CsMember>, cache: &mut ValueCache) -> Vec<VariableValue> {
    members
        .into_iter()
        .map(|m| {
            let cache_id = if m.csHandle > 0 { cache.store_cs_handle(m.csHandle) } else { 0 };
            let name_type = if m.nameType == 0 { LUA_TSTRING } else { m.nameType };
            let value_type = if cache_id > 0 { LUA_TUSERDATA } else { m.valueType };
            let value_type_name = if cache_id > 0 && m.valueTypeName.is_empty() {
                "C#".to_owned()
            } else {
                m.valueTypeName
            };
            VariableValue {
                name: m.name,
                nameType: name_type,
                value: m.value,
                valueType: value_type,
                valueTypeName: value_type_name,
                cacheId: cache_id,
                children: None,
            }
        })
        .collect()
}

/// Expands a nested C# object handle stored in `cache` (used by `EvalReq { cacheId }`).
pub fn describe_cs_handle(handle: i32, name: String, cache: &mut ValueCache) -> Option<VariableValue> {
    let res = csobj::query(csobj::MODE_EXPAND_HANDLE, handle)?;
    let children = convert_cs_children(res.children, cache);
    let summary = if !res.summary.is_empty() {
        res.summary
    } else if !res.typeName.is_empty() {
        res.typeName
    } else {
        "C# object".to_owned()
    };
    Some(VariableValue {
        name,
        nameType: LUA_TSTRING,
        value: summary,
        valueType: LUA_TUSERDATA,
        valueTypeName: "C#".to_owned(),
        cacheId: 0,
        children: Some(children),
    })
}

/// Renders the value at `idx` (children down to `depth` levels) without invoking metamethods.
///
/// # Safety
/// `idx` must be a valid stack index of `l`.
pub unsafe fn describe(
    api: &LuaApi,
    xlua_tocsobj: Option<XluaToCsObjSafeFn>,
    l: *mut lua_State,
    idx: c_int,
    name: String,
    name_type: c_int,
    depth: i32,
    cache: &mut ValueCache,
) -> VariableValue {
    if (api.lua_checkstack)(l, 8) == 0 {
        return placeholder(name, "<stack overflow>");
    }
    let idx = (api.lua_absindex)(l, idx);
    let t = (api.lua_type)(l, idx);
    let mut type_name = cstr((api.lua_typename)(l, t));
    let mut cache_id = 0;
    let mut children = None;
    let value = match t {
        LUA_TNIL => "nil".to_owned(),
        LUA_TBOOLEAN => if (api.lua_toboolean)(l, idx) != 0 { "true" } else { "false" }.to_owned(),
        LUA_TNUMBER => copy_to_string(api, l, idx),
        LUA_TSTRING => to_string(api, l, idx),
        LUA_TFUNCTION => function_value(api, l, idx),
        LUA_TTABLE => {
            cache_id = cache.store(api, l, idx);
            if depth > 0 {
                children = Some(table_children(api, xlua_tocsobj, l, idx, depth - 1, cache));
            }
            format!("table: {:p}", (api.lua_topointer)(l, idx))
        }
        LUA_TUSERDATA => {
            cache_id = cache.store(api, l, idx);
            let obj_id = xlua_tocsobj.map_or(-1, |f| f(l, idx));
            let cs_res = if obj_id >= 0 && csobj::has_inspector() {
                let mode = if depth > 0 { csobj::MODE_EXPAND_XLUA } else { csobj::MODE_SUMMARIZE_XLUA };
                csobj::query(mode, obj_id)
            } else {
                None
            };
            if let Some(res) = cs_res {
                type_name = "C#".to_owned();
                if depth > 0 {
                    let mut c = convert_cs_children(res.children, cache);
                    push_metatable_child(api, xlua_tocsobj, l, idx, depth - 1, cache, &mut c);
                    children = Some(c);
                }
                if !res.summary.is_empty() {
                    res.summary
                } else if !res.typeName.is_empty() {
                    format!("{}: {:p}", res.typeName, (api.lua_topointer)(l, idx))
                } else {
                    format!("C#: {:p}", (api.lua_topointer)(l, idx))
                }
            } else {
                if depth > 0 {
                    let mut c = Vec::new();
                    push_metatable_child(api, xlua_tocsobj, l, idx, depth - 1, cache, &mut c);
                    children = Some(c);
                }
                match metatable_name(api, l, idx) {
                    // xLua registers one metatable per C# type via luaL_newmetatable(type.FullName)
                    Some(cs) => {
                        type_name = "C#".to_owned();
                        format!("{cs}: {:p}", (api.lua_topointer)(l, idx))
                    }
                    None => format!("userdata: {:p}", (api.lua_topointer)(l, idx)),
                }
            }
        }
        _ => format!("{}: {:p}", type_name, (api.lua_topointer)(l, idx)),
    };
    VariableValue {
        name,
        nameType: name_type,
        value,
        valueType: t,
        valueTypeName: type_name,
        cacheId: cache_id,
        children,
    }
}

fn placeholder(name: String, value: &str) -> VariableValue {
    VariableValue {
        name,
        nameType: LUA_TSTRING,
        value: value.to_owned(),
        valueType: LUA_TNIL,
        valueTypeName: String::new(),
        cacheId: 0,
        children: None,
    }
}

unsafe fn table_children(
    api: &LuaApi,
    xlua_tocsobj: Option<XluaToCsObjSafeFn>,
    l: *mut lua_State,
    t: c_int,
    depth: i32,
    cache: &mut ValueCache,
) -> Vec<VariableValue> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    (api.lua_pushnil)(l);
    while (api.lua_next)(l, t) != 0 {
        // stack: key (-2), value (-1)
        if out.len() < MAX_CHILDREN {
            let (kname, ktype) = key_name(api, l, -2);
            out.push(describe(api, xlua_tocsobj, l, -1, kname, ktype, depth, cache));
        } else {
            skipped += 1;
        }
        api.pop(l, 1);
    }
    if skipped > 0 {
        out.push(placeholder("(more)".into(), &format!("{skipped} more entries not shown")));
    }
    push_metatable_child(api, xlua_tocsobj, l, t, depth, cache, &mut out);
    out
}

unsafe fn push_metatable_child(
    api: &LuaApi,
    xlua_tocsobj: Option<XluaToCsObjSafeFn>,
    l: *mut lua_State,
    idx: c_int,
    depth: i32,
    cache: &mut ValueCache,
    out: &mut Vec<VariableValue>,
) {
    if (api.lua_getmetatable)(l, idx) != 0 {
        out.push(describe(api, xlua_tocsobj, l, -1, "(metatable)".into(), LUA_TSTRING, depth, cache));
        api.pop(l, 1);
    }
}

unsafe fn metatable_name(api: &LuaApi, l: *mut lua_State, idx: c_int) -> Option<String> {
    if (api.lua_getmetatable)(l, idx) == 0 {
        return None;
    }
    let name = if api.raw_get_str(l, -1, "__name") == LUA_TSTRING {
        Some(to_string(api, l, -1))
    } else {
        None
    };
    api.pop(l, 2);
    name.filter(|n| !n.is_empty())
}

/// Name + `nameType` for a table key (the IDE renders non-string names as `[name]`).
unsafe fn key_name(api: &LuaApi, l: *mut lua_State, idx: c_int) -> (String, c_int) {
    let t = (api.lua_type)(l, idx);
    match t {
        LUA_TSTRING => (to_string(api, l, idx), LUA_TSTRING),
        // never lua_tolstring a key in place: it would break lua_next
        LUA_TNUMBER => (copy_to_string(api, l, idx), LUA_TNUMBER),
        LUA_TBOOLEAN => ((if (api.lua_toboolean)(l, idx) != 0 { "true" } else { "false" }).into(), LUA_TBOOLEAN),
        _ => (format!("{}: {:p}", cstr((api.lua_typename)(l, t)), (api.lua_topointer)(l, idx)), t),
    }
}

unsafe fn function_value(api: &LuaApi, l: *mut lua_State, idx: c_int) -> String {
    let ptr = (api.lua_topointer)(l, idx);
    let mut d = lua_Debug::zeroed();
    (api.lua_pushvalue)(l, idx);
    if (api.lua_getinfo)(l, c">S".as_ptr(), &mut d) == 0 {
        return format!("function: {ptr:p}");
    }
    if cstr(d.what) == "C" {
        format!("function: builtin {ptr:p}")
    } else {
        format!("function: {}:{}", display_path(&source_of(&d), &[]), d.linedefined)
    }
}

/// `tostring` for numbers / strings without converting the stack slot in place.
unsafe fn copy_to_string(api: &LuaApi, l: *mut lua_State, idx: c_int) -> String {
    (api.lua_pushvalue)(l, idx);
    let s = to_string(api, l, -1);
    api.pop(l, 1);
    s
}

pub unsafe fn to_string(api: &LuaApi, l: *mut lua_State, idx: c_int) -> String {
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

/// Short single-line rendering used for log points and error messages.
pub unsafe fn brief(api: &LuaApi, l: *mut lua_State, idx: c_int) -> String {
    let idx = (api.lua_absindex)(l, idx);
    match (api.lua_type)(l, idx) {
        LUA_TNIL => "nil".into(),
        LUA_TBOOLEAN => if (api.lua_toboolean)(l, idx) != 0 { "true" } else { "false" }.into(),
        LUA_TNUMBER => copy_to_string(api, l, idx),
        LUA_TSTRING => to_string(api, l, idx),
        LUA_TFUNCTION => function_value(api, l, idx),
        LUA_TUSERDATA => match metatable_name(api, l, idx) {
            Some(cs) => format!("{cs}: {:p}", (api.lua_topointer)(l, idx)),
            None => format!("userdata: {:p}", (api.lua_topointer)(l, idx)),
        },
        t => format!("{}: {:p}", cstr((api.lua_typename)(l, t)), (api.lua_topointer)(l, idx)),
    }
}

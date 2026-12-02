//! Expression evaluation in a paused frame (Watch / Evaluate, conditional breakpoints, log points).
//!
//! The expression is compiled as
//!
//! ```lua
//! local up1, up2, …, loc1, loc2, … = ...
//! return <expr>
//! ```
//!
//! and called with the frame's upvalues and locals as arguments, so `nil` locals correctly shadow
//! globals and inner locals shadow outer ones (duplicates are removed, the innermost wins). The
//! chunk's `_ENV` is set to the frame's `_ENV`, so globals resolve exactly as in the frame.
//! Everything runs under `lua_pcall`; inside a hook Lua disables hooks (`allowhook = 0`), so the
//! evaluation never re-enters the debugger. Assignments only change the copies (setValue is P4).

use std::ffi::c_int;

use crate::api::*;
use crate::variables::{brief, cstr};

#[derive(Clone, Copy)]
enum Src {
    Upvalue(c_int),
    Local(c_int),
}

/// Lua allows at most 200 locals per function; keep headroom for the chunk itself.
const MAX_NAMES: usize = 190;

/// Evaluates `expr` in frame `level` of `l` and leaves exactly one value on the stack.
/// On error, nothing is left on the stack.
///
/// # Safety
/// `l` must be the live state paused in the hook on this thread.
pub unsafe fn eval(api: &LuaApi, l: *mut lua_State, level: c_int, expr: &str) -> Result<(), String> {
    let base = (api.lua_gettop)(l);
    let r = eval_inner(api, l, level, expr, base);
    match r {
        Ok(()) => {
            // keep only the result
            let top = (api.lua_gettop)(l);
            if top > base + 1 {
                api.insert(l, base + 1);
                (api.lua_settop)(l, base + 1);
            }
            Ok(())
        }
        Err(e) => {
            (api.lua_settop)(l, base);
            Err(e)
        }
    }
}

unsafe fn eval_inner(api: &LuaApi, l: *mut lua_State, level: c_int, expr: &str, base: c_int) -> Result<(), String> {
    if (api.lua_checkstack)(l, 16) == 0 {
        return Err("Lua stack overflow".into());
    }
    let mut ar = lua_Debug::zeroed();
    if (api.lua_getstack)(l, level, &mut ar) == 0 {
        return Err(format!("invalid stack level {level}"));
    }
    // the frame's function, for its upvalues
    if (api.lua_getinfo)(l, c"f".as_ptr(), &mut ar) == 0 {
        return Err("cannot inspect frame".into());
    }
    let func = base + 1;

    let mut names: Vec<(String, Src)> = Vec::new();
    let mut env: Option<Src> = None;
    for n in 1..=255 {
        let p = (api.lua_getupvalue)(l, func, n);
        if p.is_null() {
            break;
        }
        let name = cstr(p);
        api.pop(l, 1);
        if name == "_ENV" {
            env = Some(Src::Upvalue(n));
        } else if is_identifier(&name) {
            names.push((name, Src::Upvalue(n)));
        }
    }
    for n in 1..=250 {
        let p = (api.lua_getlocal)(l, &ar, n);
        if p.is_null() {
            break;
        }
        let name = cstr(p);
        api.pop(l, 1);
        if name == "_ENV" {
            env = Some(Src::Local(n));
        } else if is_identifier(&name) {
            names.push((name, Src::Local(n)));
        }
    }
    // innermost wins: drop earlier entries with the same name
    let mut unique: Vec<(String, Src)> = Vec::with_capacity(names.len());
    for (name, src) in names.into_iter().rev() {
        if !unique.iter().any(|(n, _)| *n == name) {
            unique.push((name, src));
        }
    }
    unique.reverse();
    if unique.len() > MAX_NAMES {
        unique.drain(..unique.len() - MAX_NAMES); // outermost (upvalues) go first
    }

    let header = if unique.is_empty() {
        String::new()
    } else {
        let list: Vec<&str> = unique.iter().map(|(n, _)| n.as_str()).collect();
        format!("local {} = ...\n", list.join(", "))
    };

    // expression first; fall back to a statement (e.g. `print(x)`, `a = 1`)
    let as_expr = format!("{header}return {expr}");
    let mut writeback = false;
    if api.load(l, &as_expr, c"=(eval)") != LUA_OK {
        let expr_err = brief(api, l, -1);
        api.pop(l, 1);
        let try_wb = !unique.is_empty() && !contains_return_keyword(expr);
        if try_wb {
            let list: Vec<&str> = unique.iter().map(|(n, _)| n.as_str()).collect();
            let as_wb = format!("{header}do\n{expr}\nend\nreturn {}", list.join(", "));
            if api.load(l, &as_wb, c"=(eval)") == LUA_OK {
                writeback = true;
            } else {
                api.pop(l, 1);
            }
        }
        if !writeback {
            let as_stmt = format!("{header}{expr}");
            if api.load(l, &as_stmt, c"=(eval)") != LUA_OK {
                api.pop(l, 1);
                return Err(strip_header_line(&expr_err, !header.is_empty()));
            }
        }
    }
    let chunk = (api.lua_gettop)(l);

    if (api.lua_checkstack)(l, unique.len() as c_int + 8) == 0 {
        return Err("too many variables".into());
    }
    if let Some(src) = env {
        push_src(api, l, &ar, func, src);
        if (api.lua_setupvalue)(l, chunk, 1).is_null() {
            api.pop(l, 1);
        }
    }
    for (_, src) in &unique {
        push_src(api, l, &ar, func, *src);
    }
    let nresults = if writeback { unique.len() as c_int } else { 1 };
    if api.pcall(l, unique.len() as c_int, nresults) != LUA_OK {
        let msg = brief(api, l, -1);
        return Err(strip_header_line(&msg, false));
    }
    if writeback {
        // stack: func, val_0, val_1, ..., val_{k-1}
        for (_, src) in unique.iter().rev() {
            store_src(api, l, &ar, func, *src);
        }
        // Statements have no return value; push nil as result.
        (api.lua_pushnil)(l);
    }
    // stack: func, result
    api.insert(l, func);
    (api.lua_settop)(l, func);
    Ok(())
}

unsafe fn push_src(api: &LuaApi, l: *mut lua_State, ar: &lua_Debug, func: c_int, src: Src) {
    let pushed = match src {
        Src::Upvalue(n) => !(api.lua_getupvalue)(l, func, n).is_null(),
        Src::Local(n) => !(api.lua_getlocal)(l, ar, n).is_null(),
    };
    if !pushed {
        (api.lua_pushnil)(l);
    }
}

/// Pops top of stack and writes it back into `src`.
unsafe fn store_src(api: &LuaApi, l: *mut lua_State, ar: &lua_Debug, func: c_int, src: Src) {
    let ok = match src {
        Src::Upvalue(n) => !(api.lua_setupvalue)(l, func, n).is_null(),
        Src::Local(n) => !(api.lua_setlocal)(l, ar, n).is_null(),
    };
    if !ok {
        api.pop(l, 1);
    }
}

/// Evaluates `value_expr` in `level` and assigns it to either a cached Lua table entry
/// (`cache_id > 0`) or a frame variable (local -> upvalue -> `_ENV`). On success, leaves the
/// newly assigned value on top of the stack; on error, restores stack height.
///
/// # Safety
/// `l` must be the live state paused in the hook on this thread.
pub unsafe fn set_value(
    api: &LuaApi,
    l: *mut lua_State,
    level: c_int,
    cache: &crate::variables::ValueCache,
    cache_id: i32,
    name: &str,
    name_type: c_int,
    value_expr: &str,
) -> Result<(), String> {
    let base = (api.lua_gettop)(l);
    let r = set_value_inner(api, l, level, cache, cache_id, name, name_type, value_expr, base);
    match r {
        Ok(()) => {
            let top = (api.lua_gettop)(l);
            if top > base + 1 {
                api.insert(l, base + 1);
                (api.lua_settop)(l, base + 1);
            }
            Ok(())
        }
        Err(e) => {
            (api.lua_settop)(l, base);
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn set_value_inner(
    api: &LuaApi,
    l: *mut lua_State,
    level: c_int,
    cache: &crate::variables::ValueCache,
    cache_id: i32,
    name: &str,
    name_type: c_int,
    value_expr: &str,
    base: c_int,
) -> Result<(), String> {
    if (api.lua_checkstack)(l, 12) == 0 {
        return Err("Lua stack overflow".into());
    }
    if cache_id > 0 {
        if !cache.push(api, l, cache_id) {
            return Err("cannot modify: cached table is unavailable".into());
        }
        let tbl = (api.lua_gettop)(l);
        if (api.lua_type)(l, tbl) != LUA_TTABLE {
            return Err("cannot modify fields of a non-table value".into());
        }
        eval(api, l, level, value_expr)?;
        let val = (api.lua_gettop)(l);
        // Push key according to name_type
        match name_type {
            LUA_TSTRING => api.push_str(l, name),
            LUA_TNUMBER => {
                if let Ok(i) = name.parse::<lua_Integer>() {
                    (api.lua_pushinteger)(l, i);
                } else if let Ok(f) = name.parse::<lua_Number>() {
                    (api.lua_pushnumber)(l, f);
                } else {
                    return Err(format!("invalid numeric key `{name}`"));
                }
            }
            LUA_TBOOLEAN => (api.lua_pushboolean)(l, if name == "true" { 1 } else { 0 }),
            _ => return Err("cannot modify entry with non-primitive key".into()),
        }
        (api.lua_pushvalue)(l, val);
        (api.lua_rawset)(l, tbl);
        // Leave `val` on top (base + 1)
        api.insert(l, base + 1);
        (api.lua_settop)(l, base + 1);
        return Ok(());
    }

    // Frame variable: evaluate expression first before mutating anything.
    eval(api, l, level, value_expr)?;
    let val = (api.lua_gettop)(l);

    let mut ar = lua_Debug::zeroed();
    if (api.lua_getstack)(l, level, &mut ar) == 0 {
        return Err(format!("invalid stack level {level}"));
    }

    // 1. Innermost matching local
    let mut local_slot: Option<c_int> = None;
    let mut env_local: Option<c_int> = None;
    for n in 1..=250 {
        let p = (api.lua_getlocal)(l, &ar, n);
        if p.is_null() {
            break;
        }
        let n_str = cstr(p);
        api.pop(l, 1);
        if n_str == name {
            local_slot = Some(n);
        } else if n_str == "_ENV" {
            env_local = Some(n);
        }
    }
    if let Some(slot) = local_slot {
        (api.lua_pushvalue)(l, val);
        if (api.lua_setlocal)(l, &ar, slot).is_null() {
            api.pop(l, 1);
            return Err(format!("failed to update local `{name}`"));
        }
        return Ok(());
    }

    // 2. Matching upvalue
    if (api.lua_getinfo)(l, c"f".as_ptr(), &mut ar) == 0 {
        return Err("cannot inspect frame".into());
    }
    let func = (api.lua_gettop)(l);
    let mut up_slot: Option<c_int> = None;
    let mut env_up: Option<c_int> = None;
    for n in 1..=255 {
        let p = (api.lua_getupvalue)(l, func, n);
        if p.is_null() {
            break;
        }
        let n_str = cstr(p);
        api.pop(l, 1);
        if n_str == name {
            up_slot = Some(n);
            break;
        } else if n_str == "_ENV" {
            env_up = Some(n);
        }
    }
    if let Some(slot) = up_slot {
        (api.lua_pushvalue)(l, val);
        if (api.lua_setupvalue)(l, func, slot).is_null() {
            api.pop(l, 1);
            return Err(format!("failed to update upvalue `{name}`"));
        }
        api.pop(l, 1); // pop func
        return Ok(());
    }

    // 3. Fallback to frame `_ENV` or globals table
    let pushed_env = if let Some(slot) = env_local {
        !(api.lua_getlocal)(l, &ar, slot).is_null()
    } else if let Some(slot) = env_up {
        !(api.lua_getupvalue)(l, func, slot).is_null()
    } else {
        (api.lua_rawgeti)(l, LUA_REGISTRYINDEX, LUA_RIDX_GLOBALS) == LUA_TTABLE
    };
    if pushed_env && (api.lua_type)(l, -1) == LUA_TTABLE {
        let env_idx = (api.lua_gettop)(l);
        (api.lua_pushvalue)(l, val);
        api.raw_set_str(l, env_idx, name);
        api.pop(l, 2); // pop env and func
        return Ok(());
    }
    Err(format!("variable `{name}` not found in frame {level}"))
}

fn contains_return_keyword(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if &s[start..i] == "return" {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !matches!(
            s,
            "and" | "break" | "do" | "else" | "elseif" | "end" | "false" | "for" | "function"
                | "goto" | "if" | "in" | "local" | "nil" | "not" | "or" | "repeat" | "return"
                | "then" | "true" | "until" | "while"
        )
}

/// Error positions refer to the generated chunk; line 1 is our `local … = ...` header.
fn strip_header_line(msg: &str, has_header: bool) -> String {
    let msg = msg.strip_prefix("(eval):").map_or(msg.to_owned(), |rest| {
        // "(eval):2: message" -> "message"
        match rest.split_once(": ") {
            Some((line, m)) if line.chars().all(|c| c.is_ascii_digit()) => m.to_owned(),
            _ => rest.to_owned(),
        }
    });
    let _ = has_header;
    msg
}

/// Evaluates a breakpoint condition in the top frame. `Err` = evaluation failed.
///
/// # Safety
/// See [`eval`].
pub unsafe fn condition(api: &LuaApi, l: *mut lua_State, expr: &str) -> Result<bool, String> {
    eval(api, l, 0, expr)?;
    let truthy = (api.lua_toboolean)(l, -1) != 0;
    api.pop(l, 1);
    Ok(truthy)
}

/// Expands `{expr}` placeholders of a log point in the top frame (`{{` / `}}` are literal braces).
///
/// # Safety
/// See [`eval`].
pub unsafe fn interpolate(api: &LuaApi, l: *mut lua_State, template: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(i) = rest.find(['{', '}']) {
        out.push_str(&rest[..i]);
        let c = rest.as_bytes()[i];
        let after = &rest[i + 1..];
        if after.as_bytes().first() == Some(&c) {
            out.push(c as char); // escaped brace
            rest = &after[1..];
            continue;
        }
        if c == b'}' {
            out.push('}');
            rest = after;
            continue;
        }
        match after.find('}') {
            Some(j) => {
                let expr = after[..j].trim();
                if expr.is_empty() {
                    out.push_str("{}");
                } else {
                    match eval(api, l, 0, expr) {
                        Ok(()) => {
                            out.push_str(&brief(api, l, -1));
                            api.pop(l, 1);
                        }
                        Err(e) => {
                            out.push_str("{error: ");
                            out.push_str(&e);
                            out.push('}');
                        }
                    }
                }
                rest = &after[j + 1..];
            }
            None => {
                out.push_str(&rest[i..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers() {
        assert!(is_identifier("self"));
        assert!(is_identifier("_x1"));
        assert!(!is_identifier("(for state)"));
        assert!(!is_identifier("end"));
        assert!(!is_identifier(""));
    }

    #[test]
    fn error_positions_are_stripped() {
        assert_eq!(strip_header_line("(eval):2: attempt to index a nil value", true), "attempt to index a nil value");
        assert_eq!(strip_header_line("other: x", false), "other: x");
    }

    #[test]
    fn detects_return_keyword() {
        assert!(contains_return_keyword("return x"));
        assert!(!contains_return_keyword("x = return_val"));
        assert!(!contains_return_keyword("x = x + 1"));
    }
}

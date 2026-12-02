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
    if api.load(l, &as_expr, c"=(eval)") != LUA_OK {
        let expr_err = brief(api, l, -1);
        api.pop(l, 1);
        let as_stmt = format!("{header}{expr}");
        if api.load(l, &as_stmt, c"=(eval)") != LUA_OK {
            api.pop(l, 1);
            return Err(strip_header_line(&expr_err, !header.is_empty()));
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
    if api.pcall(l, unique.len() as c_int, 1) != LUA_OK {
        let msg = brief(api, l, -1);
        return Err(strip_header_line(&msg, false));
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
}

//! The Lua hook (adaptive `CALL | RET` + per-frame `LINE`) and the pause loop.
//!
//! Rules (plan §2.5): never panic across the FFI boundary, never call an error-raising Lua API
//! outside a `pcall` boundary while holding values that need `Drop`. All expression evaluation
//! (Watch / Evaluate, conditional breakpoints, log points) runs through `eval::eval` under
//! `lua_pcall`; while inside a hook Lua sets `allowhook = 0`, so evaluations cannot re-enter.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_int;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering::*;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::Duration;

use crate::api::*;
use crate::breakpoints::{normalize, Breakpoint, BreakpointSet};
use crate::proto::{self, cmd, DebugAction};
use crate::session::{self, PauseCmd, Session};
use crate::stepping::{stack_depth, Step, StepMode};
use crate::variables::{ValueCache, INTERNAL_CHUNK};
use crate::{eval, logging, variables};

/// The hook installed with `lua_sethook`.
///
/// # Safety
/// Called by Lua with a valid state and activation record.
pub unsafe extern "C" fn hook(l: *mut lua_State, ar: *mut lua_Debug) {
    let _ = catch_unwind(AssertUnwindSafe(|| hook_impl(l, ar)));
}

pub fn is_ours(h: lua_Hook) -> bool {
    h.map_or(false, |f| f as *const () as usize == hook as *const () as usize)
}

#[derive(Clone)]
struct CachedSource {
    raw: Box<[u8]>,
    segs: Arc<Vec<String>>,
    has_bp: bool,
    is_internal: bool,
    is_c: bool,
}

struct HookCache {
    gen: u64,
    snap: Arc<BreakpointSet>,
    /// `ar.source` pointer -> cached info. Raw bytes are verified on every hit because GC + hot
    /// reload can reuse the same address for a different chunk name.
    sources: HashMap<usize, CachedSource>,
}

thread_local! {
    static CACHE: RefCell<HookCache> = RefCell::new(HookCache {
        gen: 0,
        snap: Arc::new(BreakpointSet::default()),
        sources: HashMap::new(),
    });
}

unsafe fn source_bytes<'a>(ar: *const lua_Debug) -> &'a [u8] {
    let src = (*ar).source;
    if src.is_null() {
        return &[];
    }
    std::slice::from_raw_parts(src as *const u8, (*ar).srclen)
}

fn refresh_cache(s: &Session, c: &mut HookCache) {
    let gen = s.bp_gen.load(Acquire);
    if c.gen != gen {
        c.snap = s.snapshot();
        c.gen = gen;
        c.sources.clear();
    }
}

fn current_snapshot(s: &Session) -> Arc<BreakpointSet> {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        refresh_cache(s, &mut c);
        c.snap.clone()
    })
}

fn line_has_breakpoint(s: &Session, line: i32) -> bool {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        refresh_cache(s, &mut c);
        c.snap.lines.contains(&line)
    })
}

unsafe fn lookup_source(ar: *const lua_Debug, snap: &BreakpointSet) -> (Arc<Vec<String>>, bool, bool, bool) {
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let bytes = source_bytes(ar);
        let key = (*ar).source as usize;
        if let Some(entry) = c.sources.get(&key) {
            if entry.raw.as_ref() == bytes {
                return (entry.segs.clone(), entry.has_bp, entry.is_internal, entry.is_c);
            }
        }
        let is_c = bytes == b"=[C]";
        let is_internal = bytes == INTERNAL_CHUNK.as_bytes();
        let (segs, has_bp) = if is_c || is_internal {
            (Arc::new(Vec::new()), false)
        } else {
            let segs = Arc::new(normalize(&String::from_utf8_lossy(bytes), &snap.exts));
            let has_bp = snap.has_file(&segs);
            (segs, has_bp)
        };
        if c.sources.len() > 4096 {
            c.sources.clear();
        }
        c.sources.insert(
            key,
            CachedSource { raw: bytes.into(), segs: segs.clone(), has_bp, is_internal, is_c },
        );
        (segs, has_bp, is_internal, is_c)
    })
}

/// Applies `mask` to `l`, respecting any foreign hook (e.g. xLua profiler).
unsafe fn apply_mask(s: &Session, l: *mut lua_State, mask: c_int) {
    let api = &s.api;
    let current = (api.lua_gethook)(l);
    let ours = is_ours(current);
    if current.is_some() && !ours {
        if mask != 0 && !s.foreign_hook_warned.swap(true, AcqRel) {
            logging::warn("another Lua hook is installed (xLua profiler?); luadbg will not override it");
        }
        return;
    }
    if mask == 0 {
        if ours {
            (api.lua_sethook)(l, None, 0, 0);
        }
    } else if !ours || (api.lua_gethookmask)(l) != mask {
        s.ever_hooked.store(true, Release);
        (api.lua_sethook)(l, Some(hook), mask, 0);
    }
}

/// Synchronises `l`'s hook mask to match the current session state and `l`'s top user frame.
/// Must be called on the Lua thread (from `luadbg_poll`, `attach`, `before_resume`, `after_resume`,
/// or when leaving `pause_loop`).
///
/// # Safety
/// `l` must be null or a live `lua_State` owned by the calling thread.
pub unsafe fn sync_thread(s: &Session, l: *mut lua_State) {
    if l.is_null() {
        return;
    }
    let base = s.base_mask();
    if base == 0 {
        apply_mask(s, l, 0);
        return;
    }
    let snap = current_snapshot(s);
    let need_line = frame_needs_line(s, l, &snap, 0);
    apply_mask(s, l, if need_line { base | LUA_MASKLINE } else { base });
}

/// Decides whether `l` needs `LUA_MASKLINE` when execution is at (or about to return to) the
/// first non-internal frame at `start_level` or above.
unsafe fn frame_needs_line(
    s: &Session,
    l: *mut lua_State,
    snap: &BreakpointSet,
    start_level: c_int,
) -> bool {
    if s.pause_requested.load(Acquire) {
        return true;
    }
    let api = &s.api;
    if s.step_active.load(Acquire) {
        if let Some(st) = s.step() {
            match st.mode {
                StepMode::Into => return true,
                StepMode::NextOnThread if st.thread == l as usize => return true,
                StepMode::Over | StepMode::Out if st.thread == l as usize => {
                    let cur = stack_depth(api, l) - start_level;
                    if cur <= 0 || st.wants_line_at(l, cur) {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    if !s.has_bps.load(Acquire) {
        return false;
    }
    // Inspect the top active non-internal frame (handles resuming a yielded coroutine or
    // returning from a call into a file that has breakpoints).
    let mut level = start_level;
    while level < start_level + 8 {
        let mut d = lua_Debug::zeroed();
        if (api.lua_getstack)(l, level, &mut d) == 0 {
            return false;
        }
        if (api.lua_getinfo)(l, c"S".as_ptr(), &mut d) == 0 {
            return false;
        }
        let (_, has_bp, is_internal, is_c) = lookup_source(&d, snap);
        if is_internal {
            level += 1;
            continue;
        }
        if is_c {
            // Yielded coroutines have `coroutine.yield` (C) at level 0 and the Lua frame at level 1.
            if level == start_level {
                level += 1;
                continue;
            }
            return false;
        }
        return has_bp;
    }
    false
}

unsafe fn hook_impl(l: *mut lua_State, ar: *mut lua_Debug) {
    let Some(s) = session::get() else { return };
    let api = &s.api;

    if !s.self_checked.load(Acquire) && !self_check(s, l, ar) {
        return;
    }

    let base = s.base_mask();
    if base == 0 {
        apply_mask(s, l, 0);
        return;
    }

    match (*ar).event {
        LUA_HOOKLINE => {
            // Ultra-fast path: avoid cloning Arc<BreakpointSet> on non-breakpoint lines.
            let line = (*ar).currentline;
            let pause = s.pause_requested.load(Acquire);
            let stepping = s.step_active.load(Acquire);
            let line_has_bp = line_has_breakpoint(s, line);
            if !pause && !stepping && !line_has_bp {
                return;
            }

            let snap = current_snapshot(s);
            if (api.lua_getinfo)(l, c"S".as_ptr(), ar) == 0 {
                return;
            }
            let (segs, _, is_internal, is_c) = lookup_source(ar, &snap);
            if is_internal || is_c {
                return;
            }

            let mut hit: Option<Breakpoint> = None;
            let mut bp_stop = false;
            if line_has_bp {
                if let Some(bp) = snap.find(line, &segs) {
                    let cond_ok = match &bp.condition {
                        Some(expr) => match eval::condition(api, l, expr) {
                            Ok(v) => v,
                            Err(e) => {
                                s.send_log(2, &format!("[luadbg] condition error at {}:{}: {e}", bp.file, line));
                                false
                            }
                        },
                        None => true,
                    };
                    if cond_ok {
                        let (hit_ok, hit_err) = bp.record_hit();
                        if let Some(e) = hit_err {
                            s.send_log(2, &format!("[luadbg] hit condition error at {}:{}: {e}", bp.file, line));
                        }
                        if hit_ok {
                            if let Some(tmpl) = &bp.log_message {
                                let msg = eval::interpolate(api, l, tmpl);
                                s.send_log(0, &msg);
                            } else {
                                hit = Some(bp.clone());
                                bp_stop = true;
                            }
                        }
                    }
                }
            }

            let step_stop = stepping && s.step().map_or(false, |st| st.should_stop(api, l));
            if pause || bp_stop || step_stop {
                pause_loop(s, l, hit.as_ref(), &snap);
            }
        }
        LUA_HOOKCALL | LUA_HOOKTAILCALL => {
            let snap = current_snapshot(s);
            if (api.lua_getinfo)(l, c"S".as_ptr(), ar) == 0 {
                return;
            }
            let (_, has_bp, is_internal, is_c) = lookup_source(ar, &snap);
            if is_c || is_internal {
                return;
            }
            let need_line = if s.pause_requested.load(Acquire) || has_bp {
                true
            } else if s.step_active.load(Acquire) {
                s.step().map_or(false, |st| st.wants_line_at(l, stack_depth(api, l)))
            } else {
                false
            };
            apply_mask(s, l, if need_line { base | LUA_MASKLINE } else { base });
        }
        LUA_HOOKRET => {
            let snap = current_snapshot(s);
            // Level 0 is the function about to return; level 1 is the caller we are returning to.
            let need_line = frame_needs_line(s, l, &snap, 1);
            apply_mask(s, l, if need_line { base | LUA_MASKLINE } else { base });
        }
        _ => {}
    }
}

/// Verifies on the first hook event that our `lua_Debug` matches the one Lua was built with.
///
/// Lua writes `i_ci` at the end of `lua_Debug`; with a different `LUA_IDSIZE` it would land
/// inside `short_src` (ours stays null) or past our struct (the canary gets overwritten).
unsafe fn self_check(s: &Session, l: *mut lua_State, ar: *mut lua_Debug) -> bool {
    #[repr(C)]
    struct Guarded {
        ar: lua_Debug,
        canary: [u8; 64],
    }
    let mut g = Guarded { ar: lua_Debug::zeroed(), canary: [0xA5; 64] };
    let got = (s.api.lua_getstack)(l, 0, &mut g.ar);
    let canary_ok = g.canary.iter().all(|&b| b == 0xA5);
    let ok = got == 1 && canary_ok && !g.ar.i_ci.is_null() && g.ar.i_ci == (*ar).i_ci;
    if ok {
        s.self_checked.store(true, Release);
        logging::info("lua_Debug layout self-check passed (LUA_IDSIZE=120)");
    } else {
        s.broken.store(true, Release);
        (s.api.lua_sethook)(l, None, 0, 0);
        logging::error(&format!(
            "lua_Debug layout mismatch (getstack={got}, canary_ok={canary_ok}, i_ci={:p} vs {:p}); \
             the Lua build does not use LUA_IDSIZE=120 — debugger disabled",
            g.ar.i_ci,
            (*ar).i_ci
        ));
    }
    ok
}

unsafe fn pause_loop(s: &Session, l: *mut lua_State, hit: Option<&Breakpoint>, snap: &BreakpointSet) {
    let api = &s.api;
    let rx = s.cmd_rx.lock().unwrap_or_else(|e| e.into_inner());
    while rx.try_recv().is_ok() {} // drop stale commands

    s.pause_requested.store(false, Release);
    s.set_step(None);
    s.resuming.store(false, Release);
    s.paused.store(true, Release);

    let mut cache = ValueCache::new(api, l);
    let stacks = variables::build_stacks(
        api,
        s.xlua_tocsobj_safe,
        l,
        snap,
        hit.map(|b| b.file.as_str()),
        &mut cache,
    );
    s.send_frame(cmd::BREAK_NOTIFY, &proto::BreakNotify { cmd: cmd::BREAK_NOTIFY, stacks });

    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(PauseCmd::Action(action)) => match action {
                DebugAction::Continue | DebugAction::Stop => break,
                DebugAction::StepOver => {
                    s.set_step(Some(Step::new(api, StepMode::Over, l)));
                    break;
                }
                DebugAction::StepIn => {
                    s.set_step(Some(Step::new(api, StepMode::Into, l)));
                    break;
                }
                DebugAction::StepOut => {
                    s.set_step(Some(Step::new(api, StepMode::Out, l)));
                    break;
                }
                DebugAction::Break => {}
            },
            Ok(PauseCmd::Eval(req)) => handle_eval(s, l, &req, &mut cache),
            Ok(PauseCmd::SetValue(req)) => handle_set_value(s, l, &req, &mut cache),
            Ok(PauseCmd::Detach) => break,
            Err(RecvTimeoutError::Timeout) => {
                if !s.is_connected() {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    ValueCache::clear(api, l);
    s.paused.store(false, Release);
    drop(rx);
    sync_thread(s, l);
}

unsafe fn handle_eval(s: &Session, l: *mut lua_State, req: &proto::EvalReq, cache: &mut ValueCache) {
    let api = &s.api;
    let expand_depth = (req.depth - 1).max(0);
    let rsp = if req.cacheId > 0 {
        if let Some(cs_handle) = cache.cs_handle(req.cacheId) {
            match variables::describe_cs_handle(cs_handle, req.expr.clone(), cache) {
                Some(v) => proto::EvalRsp { cmd: cmd::EVAL_RSP, seq: req.seq, success: true, error: None, value: Some(v) },
                None => proto::EvalRsp {
                    cmd: cmd::EVAL_RSP,
                    seq: req.seq,
                    success: false,
                    error: Some("C# object is no longer available".into()),
                    value: None,
                },
            }
        } else if cache.push(api, l, req.cacheId) {
            let v = variables::describe(api, s.xlua_tocsobj_safe, l, -1, req.expr.clone(), LUA_TSTRING, expand_depth, cache);
            api.pop(l, 1);
            proto::EvalRsp { cmd: cmd::EVAL_RSP, seq: req.seq, success: true, error: None, value: Some(v) }
        } else {
            proto::EvalRsp {
                cmd: cmd::EVAL_RSP,
                seq: req.seq,
                success: false,
                error: Some("cached value expired".into()),
                value: None,
            }
        }
    } else {
        match eval::eval(api, l, req.stackLevel, &req.expr) {
            Ok(()) => {
                let v = variables::describe(api, s.xlua_tocsobj_safe, l, -1, req.expr.clone(), LUA_TSTRING, expand_depth, cache);
                api.pop(l, 1);
                proto::EvalRsp { cmd: cmd::EVAL_RSP, seq: req.seq, success: true, error: None, value: Some(v) }
            }
            Err(e) => proto::EvalRsp {
                cmd: cmd::EVAL_RSP,
                seq: req.seq,
                success: false,
                error: Some(e),
                value: None,
            },
        }
    };
    s.send_frame(cmd::EVAL_RSP, &rsp);
}

unsafe fn handle_set_value(s: &Session, l: *mut lua_State, req: &proto::SetValueReq, cache: &mut ValueCache) {
    let api = &s.api;
    let name_type = if req.nameType == 0 { LUA_TSTRING } else { req.nameType };
    let rsp = match eval::set_value(api, l, req.stackLevel, cache, req.cacheId, &req.name, name_type, &req.value) {
        Ok(()) => {
            let v = variables::describe(api, s.xlua_tocsobj_safe, l, -1, req.name.clone(), name_type, 0, cache);
            api.pop(l, 1);
            proto::SetValueRsp { cmd: cmd::SET_VALUE_RSP, seq: req.seq, success: true, error: None, value: Some(v) }
        }
        Err(e) => proto::SetValueRsp {
            cmd: cmd::SET_VALUE_RSP,
            seq: req.seq,
            success: false,
            error: Some(e),
            value: None,
        },
    };
    s.send_frame(cmd::SET_VALUE_RSP, &rsp);
}

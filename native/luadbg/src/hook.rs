//! The Lua hook and the pause loop.
//!
//! Rules (see plan §2.5): never panic across the FFI boundary, never call a Lua API that can
//! raise an error (longjmp) while holding values that need `Drop`. Everything used here
//! (`lua_getstack`, `lua_getinfo`, `lua_getlocal`, `lua_getupvalue`, `lua_type`, `lua_tolstring`
//! on numbers/strings, `lua_topointer`, `lua_settop`) does not raise errors except on OOM.

use std::cell::RefCell;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering::*;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::Duration;

use crate::api::*;
use crate::breakpoints::{normalize, Breakpoint, BreakpointSet};
use crate::proto::{self, cmd, DebugAction};
use crate::session::{self, PauseCmd, Session};
use crate::stepping::{Step, StepMode};
use crate::{logging, variables};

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

struct HookCache {
    gen: u64,
    snap: Arc<BreakpointSet>,
    /// `ar.source` pointer -> (source bytes, normalised segments). Bytes are compared on every
    /// lookup because GC + hot reload can reuse the address for a different chunk name.
    sources: HashMap<usize, (Box<[u8]>, Arc<Vec<String>>)>,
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

unsafe fn hook_impl(l: *mut lua_State, ar: *mut lua_Debug) {
    let Some(s) = session::get() else { return };
    let api = &s.api;

    if !s.self_checked.load(Acquire) && !self_check(s, l, ar) {
        return;
    }

    let desired = s.desired_mask();
    if desired == 0 {
        (api.lua_sethook)(l, None, 0, 0);
        return;
    }
    // coroutines inherit the mask from the moment they were created; realign lazily
    if (api.lua_gethookmask)(l) != desired {
        (api.lua_sethook)(l, Some(hook), desired, 0);
    }
    if (*ar).event != LUA_HOOKLINE {
        return;
    }

    let line = (*ar).currentline;
    let pause = s.pause_requested.load(Acquire);
    let stepping = s.step_active.load(Acquire);

    // fast path: one atomic load + a hash lookup per line
    let gen = s.bp_gen.load(Acquire);
    let (snap, line_has_bp) = CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.gen != gen {
            c.snap = s.snapshot();
            c.gen = gen;
            c.sources.clear();
        }
        (c.snap.clone(), c.snap.lines.contains(&line))
    });
    if !pause && !stepping && !line_has_bp {
        return;
    }

    if (api.lua_getinfo)(l, c"S".as_ptr(), ar) == 0 {
        return;
    }
    let segs = CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let bytes = source_bytes(ar);
        let key = (*ar).source as usize;
        if let Some((raw, segs)) = c.sources.get(&key) {
            if raw.as_ref() == bytes {
                return segs.clone();
            }
        }
        let segs = Arc::new(normalize(&String::from_utf8_lossy(bytes), &snap.exts));
        if c.sources.len() > 4096 {
            c.sources.clear();
        }
        c.sources.insert(key, (bytes.into(), segs.clone()));
        segs
    });

    let mut hit: Option<Breakpoint> = None;
    let stop = if pause {
        true
    } else if stepping && s.step().map_or(false, |st| st.should_stop(api, l)) {
        true
    } else if line_has_bp {
        match snap.find(line, &segs) {
            Some(bp) if bp.log_message.is_some() => {
                // P0: log points print their raw template; `{expr}` interpolation comes with eval (P1)
                let msg = format!("{}:{} {}", bp.file, line, bp.log_message.as_deref().unwrap_or(""));
                s.send_log(0, &msg);
                false
            }
            Some(bp) => {
                hit = Some(bp.clone());
                true
            }
            None => false,
        }
    } else {
        false
    };

    if stop {
        pause_loop(s, l, hit.as_ref(), &snap);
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
    s.paused.store(true, Release);

    let stacks = variables::build_stacks(api, l, snap, hit.map(|b| b.file.as_str()));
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
            Ok(PauseCmd::Eval(req)) => {
                // P1: expression evaluation / table expansion
                s.send_frame(
                    cmd::EVAL_RSP,
                    &proto::EvalRsp {
                        cmd: cmd::EVAL_RSP,
                        seq: req.seq,
                        success: false,
                        error: Some("evaluate is not implemented yet (luadbg P0)".into()),
                        value: None,
                    },
                );
            }
            Ok(PauseCmd::Detach) => break,
            Err(RecvTimeoutError::Timeout) => {
                if !s.is_connected() {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    s.paused.store(false, Release);
    drop(rx);
    s.sync_hook(l);
}

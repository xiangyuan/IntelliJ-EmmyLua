//! Step state machine (P0: single-thread semantics; coroutine-aware rules come in P2).

use crate::api::{lua_Debug, lua_State, LuaApi};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepMode {
    Into,
    Over,
    Out,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub mode: StepMode,
    /// `lua_State*` (thread / coroutine) the step started in.
    pub thread: usize,
    /// Stack depth when the step started.
    pub depth: i32,
}

impl Step {
    /// # Safety
    /// `l` must be the live `lua_State` currently executing on this thread.
    pub unsafe fn new(api: &LuaApi, mode: StepMode, l: *mut lua_State) -> Self {
        Self { mode, thread: l as usize, depth: stack_depth(api, l) }
    }

    /// Called on a line event. Computes the depth lazily (only for Over/Out in the same thread).
    ///
    /// # Safety
    /// `l` must be the live `lua_State` currently executing on this thread.
    pub unsafe fn should_stop(&self, api: &LuaApi, l: *mut lua_State) -> bool {
        match self.mode {
            StepMode::Into => true,
            StepMode::Over | StepMode::Out if l as usize != self.thread => false,
            StepMode::Over => stack_depth(api, l) <= self.depth,
            StepMode::Out => stack_depth(api, l) < self.depth,
        }
    }
}

/// Number of active call levels (Lua and C) in `l`.
///
/// # Safety
/// `l` must be a live `lua_State`.
pub unsafe fn stack_depth(api: &LuaApi, l: *mut lua_State) -> i32 {
    let mut ar = lua_Debug::zeroed();
    // exponential probe, then binary search: O(log n) lua_getstack calls
    let mut hi = 1;
    while (api.lua_getstack)(l, hi, &mut ar) != 0 {
        hi *= 2;
        if hi > 1 << 20 {
            break;
        }
    }
    let mut lo = hi / 2; // level `lo` exists (or lo == 0)
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if (api.lua_getstack)(l, mid, &mut ar) != 0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    if lo == 0 && (api.lua_getstack)(l, 0, &mut ar) == 0 {
        0
    } else {
        lo + 1
    }
}

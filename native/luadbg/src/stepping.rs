//! Coroutine-aware step state machine (plan §5.2).
//!
//! * **Into**: stop on the next user Lua line in any thread (follows `coroutine.resume`).
//! * **Over**: stop on the next user Lua line in `origin_thread` with `depth <= origin_depth`.
//!   If `origin_thread` yields or finishes back to its resumer, transfer the step to the resumer
//!   so execution stops on the resumer's next user line.
//! * **Out**: stop on the next user Lua line in `origin_thread` with `depth < origin_depth`.
//!   If `origin_thread` yields or finishes, same transfer to the resumer.

use crate::api::{lua_Debug, lua_State, LuaApi};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepMode {
    Into,
    Over,
    Out,
    /// Stop on the next user line in `thread` regardless of depth (used after the stepped
    /// coroutine yielded or finished back into its resumer).
    NextOnThread,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub mode: StepMode,
    /// `lua_State*` (thread / coroutine) the step applies to.
    pub thread: usize,
    /// Stack depth when the step started (ignored for `Into` / `NextOnThread`).
    pub depth: i32,
}

impl Step {
    /// # Safety
    /// `l` must be the live `lua_State` currently executing on this thread.
    pub unsafe fn new(api: &LuaApi, mode: StepMode, l: *mut lua_State) -> Self {
        Self { mode, thread: l as usize, depth: stack_depth(api, l) }
    }

    /// Called when `co` returns (yield or finish) to `resumer`.
    /// If we were stepping Over/Out in `co`, transfers the step to `resumer`.
    pub fn transfer_on_return(&self, co: *mut lua_State, resumer: *mut lua_State) -> Option<Self> {
        if self.thread == co as usize
            && matches!(self.mode, StepMode::Over | StepMode::Out | StepMode::NextOnThread)
        {
            Some(Self { mode: StepMode::NextOnThread, thread: resumer as usize, depth: 0 })
        } else {
            None
        }
    }

    /// True if stepping requires `LUA_MASKLINE` while executing in `l` at depth `cur_depth`.
    pub fn wants_line_at(&self, l: *mut lua_State, cur_depth: i32) -> bool {
        match self.mode {
            StepMode::Into => true,
            StepMode::NextOnThread => l as usize == self.thread,
            StepMode::Over => l as usize == self.thread && cur_depth <= self.depth,
            StepMode::Out => l as usize == self.thread && cur_depth < self.depth,
        }
    }

    /// Called on a user Lua line event.
    ///
    /// # Safety
    /// `l` must be the live `lua_State` currently executing on this thread.
    pub unsafe fn should_stop(&self, api: &LuaApi, l: *mut lua_State) -> bool {
        match self.mode {
            StepMode::Into => true,
            StepMode::NextOnThread => l as usize == self.thread,
            StepMode::Over if l as usize == self.thread => stack_depth(api, l) <= self.depth,
            StepMode::Out if l as usize == self.thread => stack_depth(api, l) < self.depth,
            StepMode::Over | StepMode::Out => false,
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

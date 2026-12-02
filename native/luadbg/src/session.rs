//! Process-wide debugger session.
//!
//! The Unity Editor keeps native plugins loaded for the whole editor lifetime (domain reloads
//! and Play-mode exits do not unload them), so the session — API table, network thread, IDE
//! connection and breakpoints — lives until the editor quits. Each Play session re-attaches its
//! fresh `lua_State` through `luadbg_start`.
//!
//! Threads:
//! * **network thread**: (re)connects to the IDE, parses messages, mutates breakpoints, forwards
//!   commands to the Lua thread while it is paused.
//! * **Lua thread** (Unity main thread): runs the hook; while paused it blocks on `cmd_rx`.
//!   `lua_sethook` is only ever called from the Lua thread (hook, `luadbg_poll`, `luadbg_start`).

use std::ffi::c_int;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering::*};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use crate::api::loader::Loaded;
use crate::api::{lua_State, LuaApi, XluaToCsObjSafeFn, LUA_MASKCALL, LUA_MASKRET};
use crate::breakpoints::BreakpointSet;
use crate::proto::{self, cmd, DebugAction};
use crate::stepping::Step;
use crate::{coroutine, hook, logging};

pub enum PauseCmd {
    Action(DebugAction),
    Eval(proto::EvalReq),
    SetValue(proto::SetValueReq),
    /// IDE went away: resume immediately.
    Detach,
}

pub struct Session {
    pub api: LuaApi,
    pub xlua_tocsobj_safe: Option<XluaToCsObjSafeFn>,
    pub origin: String,
    addr: Mutex<(String, u16)>,

    /// `lua_State` of the current Play session (null when detached).
    pub main_l: AtomicPtr<lua_State>,
    /// IDE connected and sent `ReadyReq`.
    pub active: AtomicBool,
    /// True once luadbg has installed a hook on any state (used by the coroutine fast path).
    pub ever_hooked: AtomicBool,
    /// Layout self-check failed: never touch Lua again.
    pub broken: AtomicBool,
    pub self_checked: AtomicBool,
    pub pause_requested: AtomicBool,
    pub paused: AtomicBool,
    /// A resume action (Continue/Step) was queued for the paused Lua thread, which may not have
    /// cleared `paused` yet.
    pub resuming: AtomicBool,
    /// Desired hook state changed; applied on the Lua thread by `luadbg_poll`.
    pub hook_dirty: AtomicBool,
    pub step_active: AtomicBool,
    step: Mutex<Option<Step>>,

    bps: Mutex<Arc<BreakpointSet>>,
    pub has_bps: AtomicBool,
    /// Bumped on every breakpoint / extension change; the hook caches per generation.
    pub bp_gen: AtomicU64,

    writer: Mutex<Option<TcpStream>>,
    cmd_tx: Mutex<Sender<PauseCmd>>,
    pub cmd_rx: Mutex<Receiver<PauseCmd>>,
    pub foreign_hook_warned: AtomicBool,
}

static SESSION: OnceLock<Session> = OnceLock::new();
static INIT_LOCK: Mutex<()> = Mutex::new(());

pub fn get() -> Option<&'static Session> {
    SESSION.get()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Returns the session, creating it (API lookup + network thread) on first use.
pub fn init(
    loader: impl FnOnce() -> Result<Loaded, String>,
    host: &str,
    port: u16,
) -> Result<&'static Session, String> {
    if let Some(s) = SESSION.get() {
        *lock(&s.addr) = (host.to_owned(), port);
        return Ok(s);
    }
    let _guard = lock(&INIT_LOCK);
    if let Some(s) = SESSION.get() {
        return Ok(s);
    }
    let loaded = loader()?;
    let (tx, rx) = channel();
    let session = Session {
        api: loaded.api,
        xlua_tocsobj_safe: loaded.xlua_tocsobj_safe,
        origin: loaded.origin,
        addr: Mutex::new((host.to_owned(), port)),
        main_l: AtomicPtr::new(ptr::null_mut()),
        active: AtomicBool::new(false),
        ever_hooked: AtomicBool::new(false),
        broken: AtomicBool::new(false),
        self_checked: AtomicBool::new(false),
        pause_requested: AtomicBool::new(false),
        paused: AtomicBool::new(false),
        resuming: AtomicBool::new(false),
        hook_dirty: AtomicBool::new(false),
        step_active: AtomicBool::new(false),
        step: Mutex::new(None),
        bps: Mutex::new(Arc::new(BreakpointSet::default())),
        has_bps: AtomicBool::new(false),
        bp_gen: AtomicU64::new(1),
        writer: Mutex::new(None),
        cmd_tx: Mutex::new(tx),
        cmd_rx: Mutex::new(rx),
        foreign_hook_warned: AtomicBool::new(false),
    };
    let _ = SESSION.set(session);
    let s = SESSION.get().expect("session just set");
    logging::info(&format!("luadbg {} loaded Lua API from {}", crate::VERSION, s.origin));
    std::thread::Builder::new()
        .name("luadbg-net".into())
        .spawn(move || s.network_loop())
        .map_err(|e| format!("failed to spawn network thread: {e}"))?;
    Ok(s)
}

impl Session {
    // ------------------------------------------------------------ shared state

    pub fn snapshot(&self) -> Arc<BreakpointSet> {
        lock(&self.bps).clone()
    }

    fn update_bps(&self, f: impl FnOnce(&mut BreakpointSet)) {
        let mut guard = lock(&self.bps);
        let mut next = (**guard).clone();
        f(&mut next);
        self.has_bps.store(!next.is_empty(), Release);
        *guard = Arc::new(next);
        self.bp_gen.fetch_add(1, AcqRel);
        self.hook_dirty.store(true, Release);
    }

    pub fn step(&self) -> Option<Step> {
        lock(&self.step).clone()
    }

    pub fn set_step(&self, step: Option<Step>) {
        let active = step.is_some();
        *lock(&self.step) = step;
        self.step_active.store(active, Release);
    }

    /// Base hook mask when debugging is active (`CALL | RET`); `LINE` is added adaptively per frame.
    /// Returns `0` when idle (no IDE, no breakpoints, no step, no pause), keeping overhead at zero.
    pub fn base_mask(&self) -> c_int {
        if self.broken.load(Relaxed) || !self.active.load(Acquire) {
            return 0;
        }
        if self.has_bps.load(Acquire)
            || self.pause_requested.load(Acquire)
            || self.step_active.load(Acquire)
        {
            LUA_MASKCALL | LUA_MASKRET
        } else {
            0
        }
    }

    /// Installs / removes our hook on `l` using adaptive per-frame `LINE` selection. Lua thread only.
    ///
    /// # Safety
    /// `l` must be a live `lua_State` owned by the calling thread.
    pub unsafe fn sync_hook(&self, l: *mut lua_State) {
        hook::sync_thread(self, l);
    }

    /// Attaches the `lua_State` of a new Play session. Lua thread only.
    ///
    /// # Safety
    /// `l` must be a live `lua_State` owned by the calling thread.
    pub unsafe fn attach(&self, l: *mut lua_State) {
        let old = self.main_l.swap(l, AcqRel);
        if !old.is_null() && old != l {
            logging::info("re-attached to a new lua_State (new Play session)");
        }
        coroutine::install(&self.api, l);
        self.bp_gen.fetch_add(1, AcqRel); // drop per-source caches of the old state
        self.sync_hook(l);
    }

    /// # Safety
    /// `l` must be live (or exactly the pointer previously attached and still valid).
    pub unsafe fn detach(&self, l: *mut lua_State) {
        if self
            .main_l
            .compare_exchange(l, ptr::null_mut(), AcqRel, Acquire)
            .is_ok()
        {
            if hook::is_ours((self.api.lua_gethook)(l)) {
                (self.api.lua_sethook)(l, None, 0, 0);
            }
        }
    }

    fn reset_debug_state(&self) {
        self.active.store(false, Release);
        self.pause_requested.store(false, Release);
        self.set_step(None);
        self.update_bps(|b| b.clear());
    }

    // ------------------------------------------------------------ outgoing

    pub fn is_connected(&self) -> bool {
        lock(&self.writer).is_some()
    }

    pub fn send_frame<T: serde::Serialize>(&self, cmd: i32, msg: &T) {
        let frame = proto::frame(cmd, msg);
        let mut guard = lock(&self.writer);
        if let Some(stream) = guard.as_mut() {
            if stream.write_all(frame.as_bytes()).and_then(|_| stream.flush()).is_err() {
                let _ = stream.shutdown(Shutdown::Both);
                *guard = None;
            }
        }
    }

    pub fn send_log(&self, kind: i32, message: &str) {
        self.send_frame(
            cmd::LOG_NOTIFY,
            &proto::LogNotify { cmd: cmd::LOG_NOTIFY, kind, message: message.to_owned() },
        );
    }

    fn send_cmd(&self, c: PauseCmd) {
        let _ = lock(&self.cmd_tx).send(c);
    }

    // ------------------------------------------------------------ network thread

    fn network_loop(&'static self) {
        loop {
            let (host, port) = lock(&self.addr).clone();
            match connect(&host, port) {
                Some(stream) => {
                    self.serve(stream);
                    std::thread::sleep(Duration::from_millis(200));
                }
                None => std::thread::sleep(Duration::from_secs(1)),
            }
        }
    }

    fn serve(&self, stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        match stream.try_clone() {
            Ok(w) => *lock(&self.writer) = Some(w),
            Err(_) => return,
        }
        logging::info("connected to IDE");
        let mut reader = BufReader::new(stream);
        let mut cmd_line = String::new();
        let mut json = String::new();
        loop {
            cmd_line.clear();
            json.clear();
            match reader.read_line(&mut cmd_line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            match reader.read_line(&mut json) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(c) = cmd_line.trim().parse::<i32>() else { continue };
            self.handle(c, json.trim_end());
        }
        if let Some(w) = lock(&self.writer).take() {
            let _ = w.shutdown(Shutdown::Both);
        }
        self.reset_debug_state();
        if self.paused.load(Acquire) {
            self.send_cmd(PauseCmd::Detach);
        }
        logging::info("IDE disconnected");
    }

    fn handle(&self, c: i32, json: &str) {
        match c {
            cmd::INIT_REQ => {
                let req: proto::InitReq = serde_json::from_str(json).unwrap_or_default();
                self.update_bps(|b| b.set_exts(req.ext));
                self.send_frame(
                    cmd::INIT_RSP,
                    &proto::InitRsp {
                        cmd: cmd::INIT_RSP,
                        version: crate::VERSION.to_owned(),
                        luaVersion: "5.4".to_owned(),
                        engine: self.origin.clone(),
                        capabilities: vec![
                            "setValue".to_owned(),
                            "hitCondition".to_owned(),
                            "csInspector".to_owned(),
                        ],
                    },
                );
                logging::info(&format!(
                    "luadbg {} attached (Lua API from {})",
                    crate::VERSION,
                    self.origin
                ));
            }
            cmd::ADD_BREAKPOINT_REQ => {
                if let Ok(req) = serde_json::from_str::<proto::BreakPointsReq>(json) {
                    self.update_bps(|b| b.add(&req.breakPoints));
                }
            }
            cmd::REMOVE_BREAKPOINT_REQ => {
                if let Ok(req) = serde_json::from_str::<proto::BreakPointsReq>(json) {
                    self.update_bps(|b| b.remove(&req.breakPoints));
                }
            }
            cmd::READY_REQ => {
                self.active.store(true, Release);
                self.hook_dirty.store(true, Release);
                if self.main_l.load(Acquire).is_null() {
                    logging::info("waiting for Lua (enter Play mode)");
                }
            }
            cmd::ACTION_REQ => {
                let Ok(req) = serde_json::from_str::<proto::ActionReq>(json) else { return };
                let Some(action) = DebugAction::from_i32(req.action) else { return };
                if action == DebugAction::Stop {
                    self.reset_debug_state();
                }
                if action == DebugAction::Break {
                    if !self.paused.load(Acquire) || self.resuming.load(Acquire) {
                        self.pause_requested.store(true, Release);
                        self.hook_dirty.store(true, Release);
                    }
                } else if self.paused.load(Acquire) {
                    self.resuming.store(true, Release);
                    self.send_cmd(PauseCmd::Action(action));
                }
            }
            cmd::EVAL_REQ => {
                let Ok(req) = serde_json::from_str::<proto::EvalReq>(json) else { return };
                if self.paused.load(Acquire) {
                    self.send_cmd(PauseCmd::Eval(req));
                } else {
                    self.send_frame(
                        cmd::EVAL_RSP,
                        &proto::EvalRsp {
                            cmd: cmd::EVAL_RSP,
                            seq: req.seq,
                            success: false,
                            error: Some("not paused".into()),
                            value: None,
                        },
                    );
                }
            }
            cmd::SET_VALUE_REQ => {
                let Ok(req) = serde_json::from_str::<proto::SetValueReq>(json) else { return };
                if self.paused.load(Acquire) {
                    self.send_cmd(PauseCmd::SetValue(req));
                } else {
                    self.send_frame(
                        cmd::SET_VALUE_RSP,
                        &proto::SetValueRsp {
                            cmd: cmd::SET_VALUE_RSP,
                            seq: req.seq,
                            success: false,
                            error: Some("not paused".into()),
                            value: None,
                        },
                    );
                }
            }
            _ => {}
        }
    }
}

fn connect(host: &str, port: u16) -> Option<TcpStream> {
    let addrs = (host, port).to_socket_addrs().ok()?;
    for addr in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
            return Some(s);
        }
    }
    None
}

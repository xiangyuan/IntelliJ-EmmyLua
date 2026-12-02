//! End-to-end test without Unity: vendored Lua 5.4.1 (LUA_IDSIZE=120) + a mock IDE that speaks
//! the Emmy protocol exactly like `EmmyDebugProcessBase` / `Transporter.kt`.
//!
//! Run with: `cargo test --features test-lua`
#![cfg(feature = "test-lua")]

use std::ffi::{c_char, c_int, CString};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use luadbg::api::{lua_Debug, lua_State, LUA_MASKLINE};
use luadbg::testing;
use serde_json::{json, Value};

extern "C" {
    fn luaL_newstate() -> *mut lua_State;
    fn luaL_openlibs(l: *mut lua_State);
    fn luaL_loadbufferx(
        l: *mut lua_State,
        buff: *const c_char,
        sz: usize,
        name: *const c_char,
        mode: *const c_char,
    ) -> c_int;
    fn lua_pcallk(
        l: *mut lua_State,
        nargs: c_int,
        nresults: c_int,
        errfunc: c_int,
        ctx: isize,
        k: Option<unsafe extern "C" fn(*mut lua_State, c_int, isize) -> c_int>,
    ) -> c_int;
    fn lua_tointegerx(l: *mut lua_State, idx: c_int, isnum: *mut c_int) -> i64;
    fn lua_tolstring(l: *mut lua_State, idx: c_int, len: *mut usize) -> *const c_char;
    fn lua_settop(l: *mut lua_State, idx: c_int);
    fn luadbg_test_layout(out: *mut c_int) -> c_int;
}

const SCRIPT: &str = "local M = {}
function M.add(a, b)
  local s = a + b
  return s
end
local r = M.add(1, 2)
r = r * 10
return r
";
const BP_FILE: &str = "/proj/Product/Lua/Game/UI/MainView.lua";

/// Runs `SCRIPT` with the given chunk name and returns its integer result.
fn run(l: *mut lua_State, chunk: &str) -> i64 {
    let name = CString::new(chunk).unwrap();
    unsafe {
        assert_eq!(
            luaL_loadbufferx(l, SCRIPT.as_ptr() as _, SCRIPT.len(), name.as_ptr(), c"t".as_ptr()),
            0
        );
        let rc = lua_pcallk(l, 0, 1, 0, 0, None);
        if rc != 0 {
            let msg = std::ffi::CStr::from_ptr(lua_tolstring(l, -1, std::ptr::null_mut()));
            panic!("script failed: {msg:?}");
        }
        let v = lua_tointegerx(l, -1, std::ptr::null_mut());
        lua_settop(l, 0);
        v
    }
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        luadbg::luadbg_poll();
        assert!(start.elapsed() < Duration::from_secs(15), "timeout waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

// ------------------------------------------------------------------ mock IDE

struct Ide {
    r: BufReader<TcpStream>,
    w: TcpStream,
}

impl Ide {
    fn accept(listener: &TcpListener) -> Self {
        let (s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        Ide { r: BufReader::new(s.try_clone().unwrap()), w: s }
    }

    fn send(&mut self, cmd: i32, mut body: Value) {
        body["cmd"] = json!(cmd);
        write!(self.w, "{cmd}\n{body}\n").unwrap();
    }

    /// Mirrors `EmmyDebugProcessBase.sendInitReq`: InitReq, breakpoints, ReadyReq.
    fn handshake(&mut self, bps: &[(&str, i32)]) {
        self.send(1, json!({"emmyHelper": "-- helper", "ext": [".lua", ".lua.txt", ""]}));
        let list: Vec<Value> = bps.iter().map(|(f, l)| json!({"file": f, "line": l})).collect();
        self.send(5, json!({ "breakPoints": list }));
        self.send(3, json!({}));
    }

    fn recv(&mut self) -> (i32, Value) {
        let mut a = String::new();
        let mut b = String::new();
        self.r.read_line(&mut a).unwrap();
        self.r.read_line(&mut b).unwrap();
        assert!(!a.is_empty(), "connection closed");
        (a.trim().parse().unwrap(), serde_json::from_str(b.trim()).unwrap())
    }

    /// Next message with `cmd`, skipping LogNotify.
    fn expect(&mut self, cmd: i32) -> Value {
        loop {
            let (c, v) = self.recv();
            if c == cmd {
                return v;
            }
            assert_eq!(c, 17, "unexpected message {c}: {v}");
        }
    }

    fn action(&mut self, a: i32) {
        self.send(9, json!({ "action": a }));
    }
}

const CONTINUE: i32 = 1;
const STEP_OVER: i32 = 2;
const STEP_OUT: i32 = 4;
const BREAK: i32 = 0;

fn top(bn: &Value) -> &Value {
    &bn["stacks"][0]
}

fn local<'a>(frame: &'a Value, name: &str) -> Option<&'a str> {
    frame["localVariables"]
        .as_array()?
        .iter()
        .find(|v| v["name"] == name)
        .and_then(|v| v["value"].as_str())
}

#[test]
fn end_to_end_with_mock_ide() {
    // --- lua_Debug layout: Rust definition == real headers
    let mut out = [0 as c_int; 6];
    unsafe { luadbg_test_layout(out.as_mut_ptr()) };
    assert_eq!(out[3], 120, "LUA_IDSIZE");
    assert_eq!(out[0] as usize, std::mem::size_of::<lua_Debug>());
    assert_eq!(out[1] as usize, std::mem::offset_of!(lua_Debug, i_ci));
    assert_eq!(out[2] as usize, std::mem::offset_of!(lua_Debug, short_src));
    assert_eq!(out[4] as usize, std::mem::offset_of!(lua_Debug, srclen));
    assert_eq!(out[5] as usize, std::mem::offset_of!(lua_Debug, currentline));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let l = unsafe { luaL_newstate() };
    unsafe { luaL_openlibs(l) };
    testing::start_linked(l, "127.0.0.1", port).unwrap();

    // IDE thread drives the conversation; `go` tells the Lua thread when to run the next script,
    // `seen` hands every BreakNotify back for assertions.
    let (go_tx, go_rx): (Sender<&'static str>, Receiver<&'static str>) = channel();
    let (seen_tx, seen_rx): (Sender<Value>, Receiver<Value>) = channel();

    let ide = thread::spawn(move || {
        // ---------- connection 1
        let mut ide = Ide::accept(&listener);
        ide.handshake(&[(BP_FILE, 3)]);

        // run 1: breakpoint via require-style chunk name, then continue
        go_tx.send("run1").unwrap();
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(CONTINUE);

        // run 2: step over, step out
        go_tx.send("run2").unwrap();
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(STEP_OVER);
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(STEP_OUT);
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(CONTINUE);

        // run 3: import-style chunk name (no '@'), eval not yet supported, remove bp while paused
        go_tx.send("run3").unwrap();
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.send(11, json!({"expr": "a", "stackLevel": 0, "cacheId": 0, "depth": 1, "seq": 42}));
        let rsp = ide.expect(12);
        assert_eq!(rsp["seq"], 42);
        assert_eq!(rsp["success"], false);
        ide.send(7, json!({"breakPoints": [{"file": BP_FILE, "line": 3}]}));
        ide.action(CONTINUE);

        // run 4: pause request (IDE "Pause" button) while Lua is idle
        ide.action(BREAK);
        go_tx.send("run4").unwrap();
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(CONTINUE);

        // ---------- disconnect, then the debugger must reconnect by itself
        go_tx.send("disconnect").unwrap();
        drop(ide);

        let mut ide = Ide::accept(&listener);
        ide.handshake(&[(BP_FILE, 4)]);
        go_tx.send("run5").unwrap();
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        // IDE vanishes while Lua is paused: Lua must resume on its own
        drop(ide);
    });

    // ---------------------------------------------------------- Lua (main) thread
    let wait_ready = || {
        wait_until("hook installed", || {
            testing::is_active() && testing::hook_mask(l) & LUA_MASKLINE != 0
        })
    };

    assert_eq!(go_rx.recv().unwrap(), "run1");
    wait_ready();
    assert_eq!(run(l, "@Game.UI.MainView"), 30);
    assert!(testing::self_check_passed(), "lua_Debug self-check");
    let bn = seen_rx.recv().unwrap();
    let f0 = top(&bn);
    assert_eq!(f0["file"], BP_FILE);
    assert_eq!(f0["line"], 3);
    assert!(f0["functionName"].as_str().unwrap().contains("add"), "{f0}");
    assert_eq!(local(f0, "a"), Some("1"));
    assert_eq!(local(f0, "b"), Some("2"));
    let f1 = &bn["stacks"][1];
    assert_eq!(f1["line"], 6);
    assert_eq!(f1["functionName"], "main chunk");
    assert_eq!(f1["file"], BP_FILE, "caller frame resolved to the IDE path");
    assert_eq!(local(f1, "M").map(|v| v.starts_with("table: ")), Some(true));

    assert_eq!(go_rx.recv().unwrap(), "run2");
    wait_ready();
    assert_eq!(run(l, "@Game.UI.MainView"), 30);
    let at_bp = seen_rx.recv().unwrap();
    assert_eq!(top(&at_bp)["line"], 3);
    let after_over = seen_rx.recv().unwrap();
    assert_eq!(top(&after_over)["line"], 4);
    assert_eq!(local(top(&after_over), "s"), Some("3"));
    let after_out = seen_rx.recv().unwrap();
    assert_eq!(top(&after_out)["functionName"], "main chunk", "{after_out}");
    let out_line = top(&after_out)["line"].as_i64().unwrap();
    assert!(out_line == 6 || out_line == 7, "step out landed on line {out_line}");

    assert_eq!(go_rx.recv().unwrap(), "run3");
    wait_ready();
    assert_eq!(run(l, "Game.UI.MainView"), 30);
    let bn = seen_rx.recv().unwrap();
    assert_eq!(top(&bn)["file"], BP_FILE);
    assert_eq!(top(&bn)["line"], 3);
    wait_until("breakpoint removed", || testing::breakpoint_count() == 0);

    assert_eq!(go_rx.recv().unwrap(), "run4");
    wait_ready(); // pause request alone must install the line hook
    assert_eq!(run(l, "@Other.Module"), 30);
    let bn = seen_rx.recv().unwrap();
    assert_eq!(top(&bn)["file"], "Other/Module", "unmatched chunk -> display path");

    assert_eq!(go_rx.recv().unwrap(), "disconnect");
    wait_until("disconnect + hook removed", || {
        !testing::is_active() && testing::hook_mask(l) == 0
    });

    assert_eq!(go_rx.recv().unwrap(), "run5");
    wait_ready();
    assert_eq!(run(l, "@Game.UI.MainView"), 30, "resumes when the IDE disappears mid-pause");
    let bn = seen_rx.recv().unwrap();
    assert_eq!(top(&bn)["line"], 4);

    ide.join().unwrap();
}

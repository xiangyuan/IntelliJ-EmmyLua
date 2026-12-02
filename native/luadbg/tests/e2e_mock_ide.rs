//! End-to-end tests without Unity: vendored Lua 5.4.1 (LUA_IDSIZE=120) + a mock IDE speaking
//! the Emmy protocol (`EmmyDebugProcessBase` / `Transporter.kt`).
//!
//! Because `Session` is process-wide (matching Unity's Editor-lifetime native plugin), all stages
//! run sequentially in one test against a single session, including a Play-mode state switch.
//!
//! Run with: `cargo test --features test-lua`
#![cfg(feature = "test-lua")]

use std::ffi::{c_char, c_int, c_void, CString};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use luadbg::api::{lua_Debug, lua_State, LUA_MASKCALL, LUA_MASKLINE, LUA_MASKRET};
use luadbg::csobj;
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
    fn lua_pushcclosure(
        l: *mut lua_State,
        f: Option<unsafe extern "C" fn(*mut lua_State) -> c_int>,
        n: c_int,
    );
    fn lua_setglobal(l: *mut lua_State, name: *const c_char);
    fn lua_pushinteger(l: *mut lua_State, n: i64);
    fn lua_newuserdatauv(l: *mut lua_State, size: usize, nuvalue: c_int) -> *mut c_void;
    fn lua_touserdata(l: *mut lua_State, idx: c_int) -> *mut c_void;
    fn luadbg_test_layout(out: *mut c_int) -> c_int;
}

static CS_RELEASE_COUNT: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn mock_xlua_tocsobj_safe(l: *mut lua_State, idx: c_int) -> c_int {
    let p = lua_touserdata(l, idx) as *const i32;
    if p.is_null() { -1 } else { *p }
}

unsafe extern "C" fn mock_cs_inspector(mode: c_int, id: c_int, out_buf: *mut u8, out_cap: c_int) -> c_int {
    if mode == csobj::MODE_RELEASE {
        CS_RELEASE_COUNT.fetch_add(1, Ordering::AcqRel);
        return 0;
    }
    let payload: &str = match (mode, id) {
        (csobj::MODE_SUMMARIZE_XLUA, 42) => {
            r#"{"typeName":"UnityEngine.GameObject","summary":"Player (GameObject)"}"#
        }
        (csobj::MODE_EXPAND_XLUA, 42) => {
            r#"{"typeName":"UnityEngine.GameObject","summary":"Player (GameObject)","children":[{"name":"name","nameType":4,"value":"Player","valueType":4,"valueTypeName":"System.String","csHandle":0},{"name":"transform","nameType":4,"value":"Player (Transform)","valueType":7,"valueTypeName":"C#","csHandle":777}]}"#
        }
        (csobj::MODE_EXPAND_HANDLE, 777) => {
            r#"{"typeName":"UnityEngine.Transform","summary":"Player (Transform)","children":[{"name":"x","nameType":4,"value":"12.5","valueType":3,"valueTypeName":"System.Single","csHandle":0}]}"#
        }
        _ => return -1,
    };
    let bytes = payload.as_bytes();
    if !out_buf.is_null() && out_cap as usize >= bytes.len() {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out_buf, bytes.len());
    }
    bytes.len() as c_int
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

const P1_EVAL_SCRIPT: &str = "G_SHADOW = 'global'
G_META_CALLED = 0
local up_val = 40
local function inner(a, b)
  local G_SHADOW = nil
  local mt = {
    __index = function() G_META_CALLED = G_META_CALLED + 1; error('must not call __index') end,
    __tostring = function() G_META_CALLED = G_META_CALLED + 1; error('must not call __tostring') end,
  }
  local tbl = setmetatable({ x = 10, nested = { k = 'v' }, [1] = 'one' }, mt)
  local z = a + b + up_val
  return z + tbl.x
end
local res = inner(1, 2)
return res
";

const P1_COND_LOG_SCRIPT: &str = "local sum = 0
for i = 1, 5 do
  sum = sum + i
end
return sum
";

const P1_REC_SCRIPT: &str = "local function fact(n)
  if n <= 1 then return 1 end
  local sub = fact(n - 1)
  return n * sub
end
return fact(4)
";

const P2_CORO_SCRIPT: &str = "local function worker(x)
  local a = x + 1
  local y = coroutine.yield(a)
  local b = y + 10
  return b
end
local co = coroutine.create(worker)
local ok1, v1 = coroutine.resume(co, 5)
local ok2, v2 = coroutine.resume(co, v1)
local total = (ok1 and v1 or 0) + (ok2 and v2 or 0)
return total
";

const BP_FILE: &str = "/proj/Product/Lua/Game/UI/MainView.lua";
const EVAL_FILE: &str = "/proj/Product/Lua/Game/EvalTest.lua";
const COND_FILE: &str = "/proj/Product/Lua/Game/CondLog.lua";
const REC_FILE: &str = "/proj/Product/Lua/Game/Rec.lua";
const CORO_FILE: &str = "/proj/Product/Lua/Game/Coro.lua";
const PRE_CORO_FILE: &str = "/proj/Product/Lua/Game/PreCoro.lua";

fn run_code(l: *mut lua_State, code: &str, chunk: &str) -> i64 {
    let name = CString::new(chunk).unwrap();
    unsafe {
        assert_eq!(
            luaL_loadbufferx(l, code.as_ptr() as _, code.len(), name.as_ptr(), c"t".as_ptr()),
            0,
            "load failed for {chunk}"
        );
        let rc = lua_pcallk(l, 0, 1, 0, 0, None);
        if rc != 0 {
            let msg = std::ffi::CStr::from_ptr(lua_tolstring(l, -1, std::ptr::null_mut()));
            panic!("script {chunk} failed: {msg:?}");
        }
        let v = lua_tointegerx(l, -1, std::ptr::null_mut());
        lua_settop(l, 0);
        v
    }
}

fn run(l: *mut lua_State, chunk: &str) -> i64 {
    run_code(l, SCRIPT, chunk)
}

unsafe extern "C" fn lua_get_mask(l: *mut lua_State) -> c_int {
    lua_pushinteger(l, testing::hook_mask(l) as i64);
    1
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
    logs: Vec<(i64, String)>,
}

impl Ide {
    fn accept(listener: &TcpListener) -> Self {
        let (s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        Ide { r: BufReader::new(s.try_clone().unwrap()), w: s, logs: Vec::new() }
    }

    fn send(&mut self, cmd: i32, mut body: Value) {
        body["cmd"] = json!(cmd);
        write!(self.w, "{cmd}\n{body}\n").unwrap();
    }

    /// Mirrors `EmmyDebugProcessBase.sendInitReq`: InitReq, breakpoints, ReadyReq.
    fn handshake(&mut self, bps: &[(&str, i32)]) {
        self.send(1, json!({"emmyHelper": "-- helper", "ext": [".lua", ".lua.txt", ""]}));
        let rsp = self.expect(2);
        assert_eq!(rsp["luaVersion"], "5.4");
        let list: Vec<Value> = bps.iter().map(|(f, l)| json!({"file": f, "line": l})).collect();
        self.send(5, json!({ "breakPoints": list }));
        self.send(3, json!({}));
    }

    fn add_bp(&mut self, bp: Value) {
        self.send(5, json!({ "breakPoints": [bp] }));
    }

    fn remove_bp(&mut self, file: &str, line: i32) {
        self.send(7, json!({ "breakPoints": [{"file": file, "line": line}] }));
    }

    fn recv(&mut self) -> (i32, Value) {
        let mut a = String::new();
        let mut b = String::new();
        self.r.read_line(&mut a).unwrap();
        self.r.read_line(&mut b).unwrap();
        assert!(!a.is_empty(), "connection closed");
        (a.trim().parse().unwrap(), serde_json::from_str(b.trim()).unwrap())
    }

    /// Next message with `cmd`, buffering any LogNotify along the way.
    fn expect(&mut self, cmd: i32) -> Value {
        loop {
            let (c, v) = self.recv();
            if c == cmd {
                return v;
            }
            if c == 17 {
                self.logs.push((
                    v["type"].as_i64().unwrap_or(0),
                    v["message"].as_str().unwrap_or("").to_owned(),
                ));
                continue;
            }
            panic!("unexpected message {c}: {v}");
        }
    }

    fn eval(&mut self, seq: i32, expr: &str, stack_level: i32, cache_id: i32, depth: i32) -> Value {
        self.send(
            11,
            json!({
                "expr": expr,
                "stackLevel": stack_level,
                "cacheId": cache_id,
                "depth": depth,
                "seq": seq
            }),
        );
        let rsp = self.expect(12);
        assert_eq!(rsp["seq"], seq);
        rsp
    }

    fn set_value(
        &mut self,
        seq: i32,
        stack_level: i32,
        cache_id: i32,
        name: &str,
        name_type: i32,
        value: &str,
    ) -> Value {
        self.send(
            18,
            json!({
                "seq": seq,
                "stackLevel": stack_level,
                "cacheId": cache_id,
                "name": name,
                "nameType": name_type,
                "value": value
            }),
        );
        let rsp = self.expect(19);
        assert_eq!(rsp["seq"], seq);
        rsp
    }

    fn action(&mut self, a: i32) {
        self.send(9, json!({ "action": a }));
    }
}

const BREAK: i32 = 0;
const CONTINUE: i32 = 1;
const STEP_OVER: i32 = 2;
const STEP_IN: i32 = 3;
const STEP_OUT: i32 = 4;

fn top(bn: &Value) -> &Value {
    &bn["stacks"][0]
}

fn local<'a>(frame: &'a Value, name: &str) -> Option<&'a Value> {
    frame["localVariables"].as_array()?.iter().find(|v| v["name"] == name)
}

fn local_val<'a>(frame: &'a Value, name: &str) -> Option<&'a str> {
    local(frame, name)?.get("value")?.as_str()
}

fn child<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    v["children"].as_array()?.iter().find(|c| c["name"] == name)
}

#[test]
fn end_to_end_p0_p1_p2() {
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
    unsafe {
        luaL_openlibs(l);
        lua_pushcclosure(l, Some(lua_get_mask), 0);
        lua_setglobal(l, c"__get_mask".as_ptr());
        let ud = lua_newuserdatauv(l, std::mem::size_of::<i32>(), 0) as *mut i32;
        *ud = 42;
        lua_setglobal(l, c"CS_OBJ".as_ptr());
        luadbg::luadbg_set_cs_inspector(Some(mock_cs_inspector));
    }

    // Create two coroutines BEFORE connecting to the IDE (tests P2 pre-existing coroutine propagation).
    testing::start_linked_with_csobj(l, "127.0.0.1", port, Some(mock_xlua_tocsobj_safe)).unwrap();
    run_code(
        l,
        "PRE_CO = coroutine.create(function(x)
  local r = x * 2
  return r + 1
end)
PRE_WRAP = coroutine.wrap(function(x)
  local w = x + 100
  return w, nil, 'tail'
end)
return 0
",
        "@Game.PreCoro",
    );

    let (go_tx, go_rx): (Sender<&'static str>, Receiver<&'static str>) = channel();
    let (done_tx, done_rx): (Sender<&'static str>, Receiver<&'static str>) = channel();
    let (seen_tx, seen_rx): (Sender<Value>, Receiver<Value>) = channel();

    let ide = thread::spawn(move || {
        let sync = |stage: &'static str| {
            go_tx.send(stage).unwrap();
        };
        let wait_done = |stage: &'static str| {
            assert_eq!(done_rx.recv().unwrap(), stage);
        };

        // ============================================================ P0 baseline
        let mut ide = Ide::accept(&listener);
        ide.handshake(&[(BP_FILE, 3)]);

        sync("run1");
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(CONTINUE);
        wait_done("run1");

        sync("run2");
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(STEP_OVER);
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(STEP_OUT);
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(CONTINUE);
        wait_done("run2");

        sync("run3");
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        let rsp = ide.eval(42, "a + b", 0, 0, 1);
        assert_eq!(rsp["success"], true);
        assert_eq!(rsp["value"]["value"], "3");
        ide.remove_bp(BP_FILE, 3);
        ide.action(CONTINUE);
        wait_done("run3");

        ide.action(BREAK);
        sync("run4");
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(CONTINUE);
        wait_done("run4");

        // ============================================================ P1: eval & table expansion
        ide.add_bp(json!({"file": EVAL_FILE, "line": 12}));
        sync("p1_eval");
        let bn = ide.expect(13);
        let f0 = top(&bn);
        assert_eq!(f0["line"], 12);
        let r_shadow = ide.eval(101, "G_SHADOW", 0, 0, 1);
        assert_eq!(r_shadow["success"], true);
        assert_eq!(r_shadow["value"]["value"], "nil");
        let r_up = ide.eval(102, "a + b + up_val", 0, 0, 1);
        assert_eq!(r_up["success"], true);
        assert_eq!(r_up["value"]["value"], "43");
        let r_err = ide.eval(103, "no_such_table.field", 0, 0, 1);
        assert_eq!(r_err["success"], false);
        let tbl_cid = local(f0, "tbl").unwrap()["cacheId"].as_i64().unwrap() as i32;
        assert!(tbl_cid > 0, "table must get a non-zero cacheId: {f0}");
        let r_tbl = ide.eval(104, "tbl", 0, tbl_cid, 2);
        assert_eq!(r_tbl["success"], true);
        let tv = &r_tbl["value"];
        assert_eq!(child(tv, "x").unwrap()["value"], "10");
        assert_eq!(child(tv, "1").unwrap()["value"], "one");
        assert!(child(tv, "(metatable)").is_some(), "metatable should be exposed: {tv}");
        let nested_cid = child(tv, "nested").unwrap()["cacheId"].as_i64().unwrap() as i32;
        assert!(nested_cid > 0);
        let r_nested = ide.eval(105, "tbl[\"nested\"]", 0, nested_cid, 2);
        assert_eq!(r_nested["success"], true);
        assert_eq!(child(&r_nested["value"], "k").unwrap()["value"], "v");
        let r_meta = ide.eval(106, "G_META_CALLED", 0, 0, 1);
        assert_eq!(r_meta["value"]["value"], "0", "metamethods must not be invoked");
        let r_outer = ide.eval(107, "up_val", 1, 0, 1);
        assert_eq!(r_outer["success"], true);
        assert_eq!(r_outer["value"]["value"], "40");
        ide.remove_bp(EVAL_FILE, 12);
        ide.action(CONTINUE);
        wait_done("p1_eval");

        // ============================================================ P1: conditional + log point
        ide.logs.clear();
        ide.add_bp(json!({"file": COND_FILE, "line": 3, "condition": "i == 4"}));
        sync("p1_cond");
        let bn = ide.expect(13);
        assert_eq!(local_val(top(&bn), "i"), Some("4"), "condition i==4");
        ide.remove_bp(COND_FILE, 3);
        ide.action(CONTINUE);
        wait_done("p1_cond");

        ide.logs.clear();
        ide.add_bp(json!({"file": COND_FILE, "line": 3, "condition": "missing_tbl.x > 0"}));
        ide.add_bp(json!({"file": COND_FILE, "line": 5}));
        sync("p1_cond_err");
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 5);
        assert!(
            ide.logs.iter().any(|(k, m)| *k == 2 && m.contains("condition error")),
            "expected condition error log, got {:?}",
            ide.logs
        );
        ide.remove_bp(COND_FILE, 3);
        ide.remove_bp(COND_FILE, 5);
        ide.action(CONTINUE);
        wait_done("p1_cond_err");

        ide.logs.clear();
        ide.add_bp(json!({
            "file": COND_FILE,
            "line": 3,
            "logMessage": "i={i}, dbl={i*2}, {{lit}}"
        }));
        ide.add_bp(json!({"file": COND_FILE, "line": 5}));
        sync("p1_logpoint");
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 5);
        let lp_logs: Vec<&str> = ide
            .logs
            .iter()
            .filter(|(k, _)| *k == 0)
            .map(|(_, m)| m.as_str())
            .collect();
        assert_eq!(
            lp_logs,
            vec![
                "i=1, dbl=2, {lit}",
                "i=2, dbl=4, {lit}",
                "i=3, dbl=6, {lit}",
                "i=4, dbl=8, {lit}",
                "i=5, dbl=10, {lit}",
            ]
        );
        ide.remove_bp(COND_FILE, 3);
        ide.remove_bp(COND_FILE, 5);
        ide.action(CONTINUE);
        wait_done("p1_logpoint");

        // ============================================================ P1: adaptive mask + recursion
        ide.add_bp(json!({"file": REC_FILE, "line": 3}));
        sync("p1_adaptive_and_rec");
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 3);
        assert_eq!(local_val(top(&bn), "n"), Some("4"));
        ide.remove_bp(REC_FILE, 3);
        ide.action(STEP_OVER);
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 4);
        assert_eq!(local_val(top(&bn), "n"), Some("4"));
        assert_eq!(local_val(top(&bn), "sub"), Some("6"));
        ide.action(CONTINUE);
        wait_done("p1_adaptive_and_rec");

        // ============================================================ P2: pre-existing coroutines
        ide.add_bp(json!({"file": PRE_CORO_FILE, "line": 2}));
        ide.add_bp(json!({"file": PRE_CORO_FILE, "line": 6}));
        sync("p2_pre_coro");
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 2);
        assert_eq!(local_val(top(&bn), "x"), Some("7"));
        for st in bn["stacks"].as_array().unwrap() {
            assert!(!st["file"].as_str().unwrap().contains("luadbg"), "internal frame leaked: {bn}");
        }
        ide.action(CONTINUE);
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 6);
        assert_eq!(local_val(top(&bn), "x"), Some("5"));
        ide.remove_bp(PRE_CORO_FILE, 2);
        ide.remove_bp(PRE_CORO_FILE, 6);
        ide.action(CONTINUE);
        wait_done("p2_pre_coro");

        // ============================================================ P2: coroutine stepping (§5.2)
        ide.add_bp(json!({"file": CORO_FILE, "line": 8}));
        sync("p2_coro_step1");
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 8);
        ide.remove_bp(CORO_FILE, 8);
        ide.action(STEP_IN);
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 2, "Step Into should enter coroutine: {bn}");
        assert_eq!(local_val(top(&bn), "x"), Some("5"));
        ide.action(STEP_OVER);
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 3);
        ide.action(STEP_OVER);
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 9, "Step Over across yield must land in resumer: {bn}");
        assert_eq!(local_val(top(&bn), "v1"), Some("6"));
        ide.action(STEP_OVER);
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 10, "Step Over in resumer skips un-breakpointed coroutine: {bn}");
        assert_eq!(local_val(top(&bn), "v2"), Some("16"));
        ide.action(CONTINUE);
        wait_done("p2_coro_step1");

        ide.add_bp(json!({"file": CORO_FILE, "line": 3}));
        sync("p2_coro_yield_bp_and_out");
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 3);
        ide.remove_bp(CORO_FILE, 3);
        ide.add_bp(json!({"file": CORO_FILE, "line": 4}));
        ide.action(CONTINUE);
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 4, "breakpoint added before second resume must hit");
        ide.remove_bp(CORO_FILE, 4);
        ide.action(STEP_OUT);
        let bn = ide.expect(13);
        assert_eq!(top(&bn)["line"], 10, "Step Out across coroutine finish must land in resumer: {bn}");
        ide.action(CONTINUE);
        wait_done("p2_coro_yield_bp_and_out");

        // ============================================================ P4: hitCondition
        ide.add_bp(json!({"file": COND_FILE, "line": 3, "hitCondition": "== 3"}));
        sync("p4_hit_eq");
        let bn = ide.expect(13);
        assert_eq!(local_val(top(&bn), "i"), Some("3"), "hitCondition == 3");
        ide.remove_bp(COND_FILE, 3);
        ide.action(CONTINUE);
        wait_done("p4_hit_eq");

        ide.add_bp(json!({"file": COND_FILE, "line": 3, "hitCondition": "% 2"}));
        sync("p4_hit_mod");
        let bn = ide.expect(13);
        assert_eq!(local_val(top(&bn), "i"), Some("2"), "hitCondition % 2 (1st)");
        ide.action(CONTINUE);
        let bn = ide.expect(13);
        assert_eq!(local_val(top(&bn), "i"), Some("4"), "hitCondition % 2 (2nd)");
        ide.remove_bp(COND_FILE, 3);
        ide.action(CONTINUE);
        wait_done("p4_hit_mod");

        // ============================================================ P4: setValue + statement write-back
        ide.add_bp(json!({"file": EVAL_FILE, "line": 11}));
        sync("p4_set_value");
        let bn = ide.expect(13);
        let f0 = top(&bn);
        let tbl_cid = local(f0, "tbl").unwrap()["cacheId"].as_i64().unwrap() as i32;
        // Modify local `a`: 1 -> 10
        let r1 = ide.set_value(201, 0, 0, "a", 4, "10");
        assert_eq!(r1["success"], true, "set local a: {r1}");
        assert_eq!(r1["value"]["value"], "10");
        // Modify upvalue `up_val`: 40 -> 100
        let r2 = ide.set_value(202, 0, 0, "up_val", 4, "100");
        assert_eq!(r2["success"], true, "set upvalue up_val: {r2}");
        assert_eq!(r2["value"]["value"], "100");
        // Modify table field `tbl.x`: 10 -> 50 via cacheId
        let r3 = ide.set_value(203, 0, tbl_cid, "x", 4, "50");
        assert_eq!(r3["success"], true, "set tbl.x: {r3}");
        assert_eq!(r3["value"]["value"], "50");
        // Modify numeric table key `tbl[1]`: "one" -> "uno"
        let r4 = ide.set_value(204, 0, tbl_cid, "1", 3, "'uno'");
        assert_eq!(r4["success"], true, "set tbl[1]: {r4}");
        assert_eq!(r4["value"]["value"], "uno");
        // Modify local `b` via statement eval write-back: 2 -> 20
        let r5 = ide.eval(205, "b = 20", 0, 0, 1);
        assert_eq!(r5["success"], true, "statement write-back b=20: {r5}");
        let r6 = ide.eval(206, "tbl[1]", 0, 0, 1);
        assert_eq!(r6["value"]["value"], "uno");
        ide.remove_bp(EVAL_FILE, 11);
        ide.action(CONTINUE);
        wait_done("p4_set_value");

        // ============================================================ P4: C# userdata reflection inspector
        const CS_FILE: &str = "/Users/dev/Product/Lua/Game/CsObjTest.lua";
        ide.add_bp(json!({"file": CS_FILE, "line": 2}));
        sync("p4_cs_inspector");
        let bn = ide.expect(13);
        let go_var = local(top(&bn), "go").expect("local go");
        assert_eq!(go_var["valueTypeName"], "C#");
        assert_eq!(go_var["value"], "Player (GameObject)");
        let go_cid = go_var["cacheId"].as_i64().unwrap() as i32;
        assert!(go_cid > 0);
        let r_go = ide.eval(301, "go", 0, go_cid, 2);
        assert_eq!(r_go["success"], true, "expand C# root: {r_go}");
        assert_eq!(child(&r_go["value"], "name").unwrap()["value"], "Player");
        let tf_node = child(&r_go["value"], "transform").expect("transform child");
        assert_eq!(tf_node["valueTypeName"], "C#");
        let tf_cid = tf_node["cacheId"].as_i64().unwrap() as i32;
        assert!(tf_cid > 0, "nested C# object must get a cacheId: {tf_node}");
        let r_tf = ide.eval(302, "go.transform", 0, tf_cid, 2);
        assert_eq!(r_tf["success"], true, "expand nested C# handle: {r_tf}");
        assert_eq!(child(&r_tf["value"], "x").unwrap()["value"], "12.5");
        ide.remove_bp(CS_FILE, 2);
        ide.action(CONTINUE);
        wait_done("p4_cs_inspector");

        // ============================================================ Play-mode state switch
        ide.add_bp(json!({"file": BP_FILE, "line": 4}));
        sync("play_switch");
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        ide.action(CONTINUE);
        wait_done("play_switch");

        // ============================================================ Disconnect & reconnect
        sync("disconnect");
        drop(ide);

        let mut ide = Ide::accept(&listener);
        ide.handshake(&[(BP_FILE, 4)]);
        sync("run5");
        let bn = ide.expect(13);
        seen_tx.send(bn).unwrap();
        drop(ide);
    });

    // ---------------------------------------------------------- Lua (main) thread
    let wait_ready = |state: *mut lua_State| {
        wait_until("hook installed", || testing::is_active() && testing::hook_mask(state) != 0)
    };

    assert_eq!(go_rx.recv().unwrap(), "run1");
    wait_ready(l);
    assert_eq!(run(l, "@Game.UI.MainView"), 30);
    assert!(testing::self_check_passed(), "lua_Debug self-check");
    let bn = seen_rx.recv().unwrap();
    let f0 = top(&bn);
    assert_eq!(f0["file"], BP_FILE);
    assert_eq!(f0["resolvedFile"], BP_FILE);
    assert_eq!(f0["line"], 3);
    assert!(f0["functionName"].as_str().unwrap().contains("add"), "{f0}");
    assert_eq!(local_val(f0, "a"), Some("1"));
    assert_eq!(local_val(f0, "b"), Some("2"));
    let f1 = &bn["stacks"][1];
    assert_eq!(f1["line"], 6);
    assert_eq!(f1["functionName"], "main chunk");
    assert_eq!(f1["file"], BP_FILE, "caller frame resolved to the IDE path");
    assert_eq!(local_val(f1, "M").map(|v| v.starts_with("table: ")), Some(true));
    done_tx.send("run1").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "run2");
    wait_ready(l);
    assert_eq!(run(l, "@Game.UI.MainView"), 30);
    let at_bp = seen_rx.recv().unwrap();
    assert_eq!(top(&at_bp)["line"], 3);
    let after_over = seen_rx.recv().unwrap();
    assert_eq!(top(&after_over)["line"], 4);
    assert_eq!(local_val(top(&after_over), "s"), Some("3"));
    let after_out = seen_rx.recv().unwrap();
    assert_eq!(top(&after_out)["functionName"], "main chunk", "{after_out}");
    let out_line = top(&after_out)["line"].as_i64().unwrap();
    assert!(out_line == 6 || out_line == 7, "step out landed on line {out_line}");
    done_tx.send("run2").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "run3");
    wait_ready(l);
    assert_eq!(run(l, "Game.UI.MainView"), 30);
    let bn = seen_rx.recv().unwrap();
    assert_eq!(top(&bn)["file"], BP_FILE);
    assert_eq!(top(&bn)["line"], 3);
    wait_until("breakpoint removed", || testing::breakpoint_count() == 0);
    done_tx.send("run3").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "run4");
    wait_until("pause hook installed", || {
        testing::is_active() && testing::hook_mask(l) & LUA_MASKLINE != 0
    });
    assert_eq!(run(l, "@Other.Module"), 30);
    let bn = seen_rx.recv().unwrap();
    assert_eq!(top(&bn)["file"], "Other/Module", "unmatched chunk -> display path");
    done_tx.send("run4").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p1_eval");
    wait_until("eval bp", || testing::breakpoint_count() == 1);
    wait_ready(l);
    assert_eq!(run_code(l, P1_EVAL_SCRIPT, "@Game.EvalTest"), 53);
    done_tx.send("p1_eval").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p1_cond");
    wait_until("cond bp", || testing::breakpoint_count() == 1);
    wait_ready(l);
    assert_eq!(run_code(l, P1_COND_LOG_SCRIPT, "@Game.CondLog"), 15);
    done_tx.send("p1_cond").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p1_cond_err");
    wait_until("cond err bps", || testing::breakpoint_count() == 2);
    wait_ready(l);
    assert_eq!(run_code(l, P1_COND_LOG_SCRIPT, "@Game.CondLog"), 15);
    done_tx.send("p1_cond_err").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p1_logpoint");
    wait_until("logpoint bps", || testing::breakpoint_count() == 2);
    wait_ready(l);
    assert_eq!(run_code(l, P1_COND_LOG_SCRIPT, "@Game.CondLog"), 15);
    done_tx.send("p1_logpoint").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p1_adaptive_and_rec");
    wait_until("rec bp", || testing::breakpoint_count() == 1);
    wait_ready(l);
    let mask_unrelated = run_code(l, "return __get_mask()", "@Game.NoBreakpointHere") as c_int;
    assert_eq!(
        mask_unrelated,
        LUA_MASKCALL | LUA_MASKRET,
        "unrelated file must NOT have LUA_MASKLINE"
    );
    assert_eq!(run_code(l, P1_REC_SCRIPT, "@Game.Rec"), 24);
    done_tx.send("p1_adaptive_and_rec").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p2_pre_coro");
    wait_until("pre coro bps", || testing::breakpoint_count() == 2);
    wait_ready(l);
    let pre_res = run_code(
        l,
        "local ok, v = coroutine.resume(PRE_CO, 7)
assert(ok and v == 15)
local a, b, c = PRE_WRAP(5)
assert(a == 105 and b == nil and c == 'tail')
local werr = coroutine.wrap(function() error('boom') end)
local ok2, msg = pcall(werr)
assert(not ok2 and tostring(msg):find('boom'))
return v + a
",
        "@Game.Driver",
    );
    assert_eq!(pre_res, 120);
    done_tx.send("p2_pre_coro").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p2_coro_step1");
    wait_until("coro bp", || testing::breakpoint_count() == 1);
    wait_ready(l);
    assert_eq!(run_code(l, P2_CORO_SCRIPT, "@Game.Coro"), 22);
    done_tx.send("p2_coro_step1").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p2_coro_yield_bp_and_out");
    wait_until("coro yield bp", || testing::breakpoint_count() == 1);
    wait_ready(l);
    assert_eq!(run_code(l, P2_CORO_SCRIPT, "@Game.Coro"), 22);
    done_tx.send("p2_coro_yield_bp_and_out").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p4_hit_eq");
    wait_until("p4 hit eq bp", || testing::breakpoint_count() == 1);
    wait_ready(l);
    assert_eq!(run_code(l, P1_COND_LOG_SCRIPT, "@Game.CondLog"), 15);
    done_tx.send("p4_hit_eq").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p4_hit_mod");
    wait_until("p4 hit mod bp", || testing::breakpoint_count() == 1);
    wait_ready(l);
    assert_eq!(run_code(l, P1_COND_LOG_SCRIPT, "@Game.CondLog"), 15);
    done_tx.send("p4_hit_mod").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p4_set_value");
    wait_until("p4 set_value bp", || testing::breakpoint_count() == 1);
    wait_ready(l);
    // a(1->10) + b(2->20) + up_val(40->100) + tbl.x(10->50) == 180
    assert_eq!(run_code(l, P1_EVAL_SCRIPT, "@Game.EvalTest"), 180);
    done_tx.send("p4_set_value").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "p4_cs_inspector");
    wait_until("p4 cs bp", || testing::breakpoint_count() == 1);
    wait_ready(l);
    let releases_before = CS_RELEASE_COUNT.load(Ordering::Acquire);
    assert_eq!(run_code(l, "local go = CS_OBJ\nreturn 7\n", "@Game.CsObjTest"), 7);
    assert!(
        CS_RELEASE_COUNT.load(Ordering::Acquire) > releases_before,
        "leaving pause must release C# inspector handles"
    );
    done_tx.send("p4_cs_inspector").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "play_switch");
    wait_until("play switch bp", || testing::breakpoint_count() == 1);
    let l2 = unsafe { luaL_newstate() };
    unsafe { luaL_openlibs(l2) };
    unsafe { luadbg::luadbg_detach(l as _) };
    testing::start_linked(l2, "127.0.0.1", port).unwrap();
    wait_ready(l2);
    assert_eq!(run(l2, "@Game.UI.MainView"), 30);
    let bn = seen_rx.recv().unwrap();
    assert_eq!(top(&bn)["line"], 4);
    done_tx.send("play_switch").unwrap();

    assert_eq!(go_rx.recv().unwrap(), "disconnect");
    wait_until("disconnect + hook removed", || {
        !testing::is_active() && testing::hook_mask(l2) == 0
    });

    assert_eq!(go_rx.recv().unwrap(), "run5");
    wait_ready(l2);
    assert_eq!(run(l2, "@Game.UI.MainView"), 30, "resumes when the IDE disappears mid-pause");
    let bn = seen_rx.recv().unwrap();
    assert_eq!(top(&bn)["line"], 4);

    ide.join().unwrap();
}

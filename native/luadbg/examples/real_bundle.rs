//! Smoke test + mini benchmark against a REAL xLua binary (no Unity needed), e.g. the arm64 slice
//! of `xlua.bundle`. The bundle is `dlopen`ed with RTLD_LOCAL exactly like Unity does, so this
//! exercises runtime symbol resolution (all P0/P1/P2 symbols + `xlua_get_registry_index`), the
//! LUA_IDSIZE=120 layout self-check, breakpoints, eval, table expansion, coroutine stepping and
//! adaptive hook overhead.
//!
//!   cargo run --release --example real_bundle -- /path/to/xlua.bundle/Contents/MacOS/xlua
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

type NewState = unsafe extern "C" fn() -> *mut c_void;
type OpenLibs = unsafe extern "C" fn(*mut c_void);
type LoadBufferX =
    unsafe extern "C" fn(*mut c_void, *const c_char, usize, *const c_char, *const c_char) -> c_int;
type PCallK = unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, isize, *const c_void) -> c_int;
type ToIntegerX = unsafe extern "C" fn(*mut c_void, c_int, *mut c_int) -> i64;
type ToLString = unsafe extern "C" fn(*mut c_void, c_int, *mut usize) -> *const c_char;
type SetTop = unsafe extern "C" fn(*mut c_void, c_int);
type GetHookMask = unsafe extern "C" fn(*mut c_void) -> c_int;

unsafe fn sym<T>(h: *mut c_void, name: &str) -> T {
    let c = CString::new(name).unwrap();
    let p = libc::dlsym(h, c.as_ptr());
    assert!(!p.is_null(), "missing symbol {name}");
    std::mem::transmute_copy(&p)
}

const SCRIPT: &str = "local function work(a, b)
  local tbl = { sum = a + b, nested = { tag = 'ok' } }
  local y = coroutine.yield(tbl.sum)
  return tbl.sum + y
end
local co = coroutine.create(work)
local ok1, v1 = coroutine.resume(co, 1, 2)
local ok2, v2 = coroutine.resume(co, 10)
return (ok1 and v1 or 0) + (ok2 and v2 or 0)
";

const BENCH_HOT: &str = "local function f(n)
  local s = 0
  for i = 1, n do s = s + i end
  return s
end
return f(200000)
";

const BP_FILE: &str = "/proj/Product/Lua/Game/UI/MainView.lua";

fn main() {
    let path = std::env::args().nth(1).expect("usage: real_bundle <path to xlua binary>");
    let cpath = CString::new(path.clone()).unwrap();
    let h = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    assert!(!h.is_null(), "dlopen failed: {:?}", unsafe { CStr::from_ptr(libc::dlerror()) });

    let (newstate, openlibs, loadbuf, pcall, toint, tostr, settop, gethookmask) = unsafe {
        (
            sym::<NewState>(h, "luaL_newstate"),
            sym::<OpenLibs>(h, "luaL_openlibs"),
            sym::<LoadBufferX>(h, "luaL_loadbufferx"),
            sym::<PCallK>(h, "lua_pcallk"),
            sym::<ToIntegerX>(h, "lua_tointegerx"),
            sym::<ToLString>(h, "lua_tolstring"),
            sym::<SetTop>(h, "lua_settop"),
            sym::<GetHookMask>(h, "lua_gethookmask"),
        )
    };
    let l = unsafe { newstate() };
    unsafe { openlibs(l) };

    let run = |code: &str, chunk: &str| unsafe {
        let name = CString::new(chunk).unwrap();
        assert_eq!(loadbuf(l, code.as_ptr() as _, code.len(), name.as_ptr(), c"t".as_ptr()), 0);
        if pcall(l, 0, 1, 0, 0, std::ptr::null()) != 0 {
            panic!("script error: {:?}", CStr::from_ptr(tostr(l, -1, std::ptr::null_mut())));
        }
        let v = toint(l, -1, std::ptr::null_mut());
        settop(l, 0);
        v
    };

    let t0 = Instant::now();
    assert_eq!(run(BENCH_HOT, "@Game.HotLoop"), 20000100000);
    let base_us = t0.elapsed().as_micros();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let host = CString::new("127.0.0.1").unwrap();
    let rc = unsafe { luadbg::luadbg_start(l, host.as_ptr(), port as c_int, std::ptr::null()) };
    assert_eq!(rc, 0, "luadbg_start: {:?}", unsafe { CStr::from_ptr(luadbg::luadbg_last_error()) });

    let t1 = Instant::now();
    assert_eq!(run(BENCH_HOT, "@Game.HotLoop"), 20000100000);
    let idle_us = t1.elapsed().as_micros();

    let ide = thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut w = s.try_clone().unwrap();
        let mut r = BufReader::new(s);
        let mut send = |cmd: i32, mut body: Value| {
            body["cmd"] = json!(cmd);
            write!(w, "{cmd}\n{body}\n").unwrap();
        };
        send(1, json!({"emmyHelper": "", "ext": [".lua", ".lua.txt", ""]}));
        send(5, json!({"breakPoints": [{"file": BP_FILE, "line": 3}]}));
        send(3, json!({}));
        let mut expect = |want: &str| loop {
            let (mut a, mut b) = (String::new(), String::new());
            r.read_line(&mut a).unwrap();
            r.read_line(&mut b).unwrap();
            let v: Value = serde_json::from_str(b.trim()).unwrap();
            if a.trim() == want {
                return v;
            }
            if a.trim() == "17" {
                println!("  [log] {}", v["message"]);
                continue;
            }
            if a.trim() == "2" {
                println!("  [init] luadbg {} (Lua {})", v["version"], v["luaVersion"]);
                continue;
            }
            panic!("unexpected {}: {v}", a.trim());
        };
        let bp = expect("13");
        send(11, json!({"expr": "a + b", "stackLevel": 0, "cacheId": 0, "depth": 1, "seq": 1}));
        let ev1 = expect("12");
        assert_eq!(ev1["success"], true);
        assert_eq!(ev1["value"]["value"], "3");
        let tbl_cid = bp["stacks"][0]["localVariables"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "tbl")
            .unwrap()["cacheId"]
            .as_i64()
            .unwrap();
        assert!(tbl_cid > 0);
        send(11, json!({"expr": "tbl", "stackLevel": 0, "cacheId": tbl_cid, "depth": 2, "seq": 2}));
        let ev2 = expect("12");
        assert_eq!(ev2["success"], true);
        send(9, json!({"action": 2}));
        let step = expect("13");
        send(9, json!({"action": 1}));
        (bp, ev2, step)
    });

    for _ in 0..500 {
        luadbg::luadbg_poll();
        thread::sleep(Duration::from_millis(10));
        if unsafe { gethookmask(l) } != 0 {
            break;
        }
    }

    let t2 = Instant::now();
    assert_eq!(run(BENCH_HOT, "@Game.HotLoop"), 20000100000);
    let adaptive_us = t2.elapsed().as_micros();

    let result = run(SCRIPT, "@Game.UI.MainView");
    let (bp, ev2, step) = ide.join().unwrap();

    assert_eq!(result, 16);
    assert_eq!(bp["stacks"][0]["file"], BP_FILE);
    assert_eq!(bp["stacks"][0]["line"], 3);
    assert_eq!(step["stacks"][0]["line"], 8);
    println!(
        "bench 200k loop (us): baseline={base_us}, attached_no_ide={idle_us}, active_bp_other_file={adaptive_us}"
    );
    println!("expand tbl: {}", ev2["value"]["children"]);
    println!("coro step-over across yield -> line {}", step["stacks"][0]["line"]);
    println!("OK: {path}");
}

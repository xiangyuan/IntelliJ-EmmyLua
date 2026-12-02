//! Smoke test against a REAL xLua binary (no Unity needed), e.g. the arm64 slice of
//! `xlua.bundle`. The bundle is `dlopen`ed with RTLD_LOCAL exactly like Unity does, so this
//! exercises luadbg's runtime symbol resolution, the LUA_IDSIZE=120 layout self-check, a breakpoint,
//! locals and step-over through a mock IDE.
//!
//!   cargo run --release --example real_bundle -- /path/to/xlua.bundle/Contents/MacOS/xlua
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

type NewState = unsafe extern "C" fn() -> *mut c_void;
type OpenLibs = unsafe extern "C" fn(*mut c_void);
type LoadBufferX =
    unsafe extern "C" fn(*mut c_void, *const c_char, usize, *const c_char, *const c_char) -> c_int;
type PCallK = unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, isize, *const c_void) -> c_int;
type ToIntegerX = unsafe extern "C" fn(*mut c_void, c_int, *mut c_int) -> i64;
type ToLString = unsafe extern "C" fn(*mut c_void, c_int, *mut usize) -> *const c_char;
type SetTop = unsafe extern "C" fn(*mut c_void, c_int);

unsafe fn sym<T>(h: *mut c_void, name: &str) -> T {
    let c = CString::new(name).unwrap();
    let p = libc::dlsym(h, c.as_ptr());
    assert!(!p.is_null(), "missing symbol {name}");
    std::mem::transmute_copy(&p)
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

fn main() {
    let path = std::env::args().nth(1).expect("usage: real_bundle <path to xlua binary>");
    let cpath = CString::new(path.clone()).unwrap();
    let h = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    assert!(!h.is_null(), "dlopen failed: {:?}", unsafe { CStr::from_ptr(libc::dlerror()) });

    let (newstate, openlibs, loadbuf, pcall, toint, tostr, settop) = unsafe {
        (
            sym::<NewState>(h, "luaL_newstate"),
            sym::<OpenLibs>(h, "luaL_openlibs"),
            sym::<LoadBufferX>(h, "luaL_loadbufferx"),
            sym::<PCallK>(h, "lua_pcallk"),
            sym::<ToIntegerX>(h, "lua_tointegerx"),
            sym::<ToLString>(h, "lua_tolstring"),
            sym::<SetTop>(h, "lua_settop"),
        )
    };
    let l = unsafe { newstate() };
    unsafe { openlibs(l) };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let host = CString::new("127.0.0.1").unwrap();
    let rc = unsafe { luadbg::luadbg_start(l, host.as_ptr(), port as c_int, std::ptr::null()) };
    assert_eq!(rc, 0, "luadbg_start: {:?}", unsafe { CStr::from_ptr(luadbg::luadbg_last_error()) });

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
        let mut expect_break = || loop {
            let (mut a, mut b) = (String::new(), String::new());
            r.read_line(&mut a).unwrap();
            r.read_line(&mut b).unwrap();
            let v: Value = serde_json::from_str(b.trim()).unwrap();
            match a.trim() {
                "13" => return v,
                "17" => println!("  [log] {}", v["message"]),
                c => panic!("unexpected {c}: {v}"),
            }
        };
        let bp = expect_break();
        send(9, json!({"action": 2})); // step over
        let step = expect_break();
        send(9, json!({"action": 1})); // continue
        (bp, step)
    });

    // Wait for the handshake to install the hook (what EditorApplication.update does in Unity).
    for _ in 0..500 {
        luadbg::luadbg_poll();
        thread::sleep(Duration::from_millis(10));
        if unsafe { sym::<unsafe extern "C" fn(*mut c_void) -> c_int>(h, "lua_gethookmask")(l) } != 0 {
            break;
        }
    }

    let result = unsafe {
        let name = CString::new("@Game.UI.MainView").unwrap();
        assert_eq!(loadbuf(l, SCRIPT.as_ptr() as _, SCRIPT.len(), name.as_ptr(), c"t".as_ptr()), 0);
        if pcall(l, 0, 1, 0, 0, std::ptr::null()) != 0 {
            panic!("script error: {:?}", CStr::from_ptr(tostr(l, -1, std::ptr::null_mut())));
        }
        let v = toint(l, -1, std::ptr::null_mut());
        settop(l, 0);
        v
    };
    let (bp, step) = ide.join().unwrap();

    let f0 = &bp["stacks"][0];
    println!("break  : {} line {} {}", f0["file"], f0["line"], f0["functionName"]);
    println!("locals : {}", f0["localVariables"]);
    let s0 = &step["stacks"][0];
    println!("step   : line {} locals {}", s0["line"], s0["localVariables"]);
    assert_eq!(result, 30);
    assert_eq!(f0["file"], BP_FILE);
    assert_eq!(f0["line"], 3);
    assert_eq!(s0["line"], 4);
    println!("OK: {path}");
}

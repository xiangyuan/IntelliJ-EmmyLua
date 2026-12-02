//! Logging to stderr (ends up in Unity's Editor.log) and, when connected, to the IDE console.

use std::ffi::{c_char, CString};
use std::sync::Mutex;

static LAST_ERROR: Mutex<Option<CString>> = Mutex::new(None);

fn emit(level: &str, kind: i32, msg: &str) {
    eprintln!("[luadbg] {level}{msg}");
    if let Some(s) = crate::session::get() {
        s.send_log(kind, &format!("[luadbg] {level}{msg}"));
    }
}

pub fn info(msg: &str) {
    emit("", 0, msg);
}

pub fn warn(msg: &str) {
    emit("warning: ", 1, msg);
}

pub fn error(msg: &str) {
    set_last_error(msg);
    emit("error: ", 2, msg);
}

pub fn set_last_error(msg: &str) {
    let c = CString::new(msg.replace('\0', " ")).unwrap_or_default();
    *LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
}

/// Pointer stays valid until the next error is recorded.
pub fn last_error_ptr() -> *const c_char {
    let guard = LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some(c) => c.as_ptr(),
        None => c"".as_ptr(),
    }
}

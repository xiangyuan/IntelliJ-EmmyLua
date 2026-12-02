//! Emmy debugger protocol, mirroring
//! `src/main/java/com/tang/intellij/lua/debugger/emmy/proto.kt`.
//!
//! Framing: `<cmd ordinal>\n<json>\n` (UTF-8). serde_json emits compact single-line JSON, so
//! embedded newlines are always escaped.
#![allow(non_snake_case)]

use serde::{Deserialize, Serialize};

/// `MessageCMD` ordinals.
pub mod cmd {
    pub const UNKNOWN: i32 = 0;
    pub const INIT_REQ: i32 = 1;
    pub const INIT_RSP: i32 = 2;
    pub const READY_REQ: i32 = 3;
    pub const READY_RSP: i32 = 4;
    pub const ADD_BREAKPOINT_REQ: i32 = 5;
    pub const ADD_BREAKPOINT_RSP: i32 = 6;
    pub const REMOVE_BREAKPOINT_REQ: i32 = 7;
    pub const REMOVE_BREAKPOINT_RSP: i32 = 8;
    pub const ACTION_REQ: i32 = 9;
    pub const ACTION_RSP: i32 = 10;
    pub const EVAL_REQ: i32 = 11;
    pub const EVAL_RSP: i32 = 12;
    pub const BREAK_NOTIFY: i32 = 13;
    pub const ATTACHED_NOTIFY: i32 = 14;
    pub const START_HOOK_REQ: i32 = 15;
    pub const START_HOOK_RSP: i32 = 16;
    pub const LOG_NOTIFY: i32 = 17;
    pub const SET_VALUE_REQ: i32 = 18;
    pub const SET_VALUE_RSP: i32 = 19;
}

/// `DebugAction` ordinals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugAction {
    Break,
    Continue,
    StepOver,
    StepIn,
    StepOut,
    Stop,
}

impl DebugAction {
    pub fn from_i32(v: i32) -> Option<Self> {
        Some(match v {
            0 => Self::Break,
            1 => Self::Continue,
            2 => Self::StepOver,
            3 => Self::StepIn,
            4 => Self::StepOut,
            5 => Self::Stop,
            _ => return None,
        })
    }
}

// ---------------------------------------------------------------- IDE -> debugger

#[derive(Debug, Deserialize, Default)]
pub struct InitReq {
    #[serde(default)]
    pub emmyHelper: Option<String>,
    #[serde(default)]
    pub ext: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct BreakPointMsg {
    pub file: String,
    pub line: i32,
    #[serde(default)]
    pub condition: Option<String>,
    #[serde(default)]
    pub logMessage: Option<String>,
    #[serde(default)]
    pub hitCondition: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BreakPointsReq {
    #[serde(default)]
    pub breakPoints: Vec<BreakPointMsg>,
}

#[derive(Debug, Deserialize)]
pub struct ActionReq {
    pub action: i32,
}

#[derive(Debug, Deserialize, Clone)]
pub struct EvalReq {
    #[serde(default)]
    pub seq: i32,
    #[serde(default)]
    pub expr: String,
    #[serde(default)]
    pub stackLevel: i32,
    #[serde(default)]
    pub cacheId: i32,
    #[serde(default)]
    pub depth: i32,
}

#[derive(Debug, Deserialize, Clone)]
pub struct SetValueReq {
    #[serde(default)]
    pub seq: i32,
    #[serde(default)]
    pub stackLevel: i32,
    #[serde(default)]
    pub cacheId: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub nameType: i32,
    #[serde(default)]
    pub value: String,
}

// ---------------------------------------------------------------- debugger -> IDE

/// `LuaValueType` ordinals equal Lua's `LUA_T*` constants; `GROUP` = 9.
#[derive(Debug, Serialize, Clone)]
pub struct VariableValue {
    pub name: String,
    pub nameType: i32,
    pub value: String,
    pub valueType: i32,
    pub valueTypeName: String,
    pub cacheId: i32,
    pub children: Option<Vec<VariableValue>>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Stack {
    pub file: String,
    pub line: i32,
    pub functionName: String,
    pub level: i32,
    pub localVariables: Vec<VariableValue>,
    pub upvalueVariables: Vec<VariableValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolvedFile: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct InitRsp {
    pub cmd: i32,
    pub version: String,
    pub luaVersion: String,
    pub engine: String,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct BreakNotify {
    pub cmd: i32,
    pub stacks: Vec<Stack>,
}

#[derive(Debug, Serialize)]
pub struct EvalRsp {
    pub cmd: i32,
    pub seq: i32,
    pub success: bool,
    pub error: Option<String>,
    pub value: Option<VariableValue>,
}

#[derive(Debug, Serialize)]
pub struct SetValueRsp {
    pub cmd: i32,
    pub seq: i32,
    pub success: bool,
    pub error: Option<String>,
    pub value: Option<VariableValue>,
}

#[derive(Debug, Serialize)]
pub struct LogNotify {
    pub cmd: i32,
    #[serde(rename = "type")]
    pub kind: i32,
    pub message: String,
}

/// Encodes one frame.
pub fn frame<T: Serialize>(cmd: i32, msg: &T) -> String {
    let json = serde_json::to_string(msg).unwrap_or_else(|_| "{}".into());
    format!("{cmd}\n{json}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ide_messages_as_sent_by_gson() {
        // Shapes produced by proto.kt via Gson (BreakPoint has no hitCondition/runToHere fields).
        let bp: BreakPointsReq = serde_json::from_str(
            r#"{"breakPoints":[{"file":"/p/Lua/Game/UI/MainView.lua","line":3}],"cmd":5}"#,
        )
        .unwrap();
        assert_eq!(bp.breakPoints[0].line, 3);
        assert!(bp.breakPoints[0].condition.is_none());

        let init: InitReq =
            serde_json::from_str(r#"{"emmyHelper":"-- code","ext":[".lua",""],"cmd":1}"#).unwrap();
        assert_eq!(init.ext, vec![".lua", ""]);

        let a: ActionReq = serde_json::from_str(r#"{"action":2,"cmd":9}"#).unwrap();
        assert_eq!(DebugAction::from_i32(a.action), Some(DebugAction::StepOver));

        let e: EvalReq = serde_json::from_str(
            r#"{"expr":"a","stackLevel":0,"cacheId":0,"depth":1,"seq":7,"cmd":11}"#,
        )
        .unwrap();
        assert_eq!(e.seq, 7);
    }

    #[test]
    fn frames_are_two_lines() {
        let f = frame(
            cmd::LOG_NOTIFY,
            &LogNotify { cmd: cmd::LOG_NOTIFY, kind: 0, message: "a\nb".into() },
        );
        assert_eq!(f.matches('\n').count(), 2);
        assert!(f.starts_with("17\n{"));
    }
}

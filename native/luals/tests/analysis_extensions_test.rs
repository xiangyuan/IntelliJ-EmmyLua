use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use emmy_luals::oop_synth::{OopSynthConfig, synthesize_workspace_oop};
use emmy_luals::project_detect::{build_recommended_emmyrc, detect_project};
use emmy_luals::runtime_snapshot::merge_runtime_snapshot_file;
use emmy_luals::source_index::SourceIndex;
use emmy_luals::sync_workspace_metadata;
use emmy_luals::unity_scan::scan_unity_xlua;
use emmylua_code_analysis::{DiagnosticCode, VirtualWorkspace};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "emmy_luals_test_{}_{}_{}",
        prefix,
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn zero_annotation_cross_file_oop_call_site_duck_typing_and_string_rules() {
    let root = make_temp_dir("full_static_lua");
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).unwrap();

    // Split across multiple files: Player.lua + PlayerMove.lua + BagManager.lua + Battle.lua + Main.lua
    // ZERO EmmyLua annotations anywhere!
    let player_src = r#"
local Player = class("Player")

function Player:ctor(name)
    self.name = name
    self.hp = 100
end

function Player:TakeDamage(dmg)
    self.hp = self.hp - dmg
end

return Player
"#;

    let player_move_src = r#"
local Player = require("Player")

function Player:Move(dx, dy)
    self.speed = 6.5
    self.isMoving = true
end
"#;

    let bag_mgr_src = r#"
local BagManager = class("BagManager")

function BagManager:ctor()
    self.capacity = 50
end

function BagManager:AddItem(itemId, count)
    return true
end

return BagManager
"#;

    let battle_src = r#"
local Battle = class("Battle")

-- Unannotated params: `attacker` inferred from call-site (Player), `victim` inferred by duck-typing!
function Battle:Hit(attacker)
    ATT_HP = attacker.hp
    ATT_SPEED = attacker.speed
end

function Battle:InspectUnit(unit)
    unit:Move(1, 0)
    local s = unit.speed + 1
    INSPECT_SPEED = s
end

return Battle
"#;

    let main_src = r#"
local Player = require("Player")
local Battle = require("Battle")

local p = Player("Arthur")
local b = Battle("arena")
b:Hit(p)

BAG = GetMgr("Bag")
BAG_CAP = BAG.capacity
Event.Emit("ON_PLAYER_LOGIN")
"#;

    fs::write(src_dir.join("Player.lua"), player_src).unwrap();
    fs::write(src_dir.join("PlayerMove.lua"), player_move_src).unwrap();
    fs::write(src_dir.join("BagManager.lua"), bag_mgr_src).unwrap();
    fs::write(src_dir.join("Battle.lua"), battle_src).unwrap();
    fs::write(src_dir.join("Main.lua"), main_src).unwrap();

    let out_dir = root.join(".emmy").join("generated");
    let sync = sync_workspace_metadata(&root, &out_dir, &OopSynthConfig::default(), false, false)
        .unwrap();

    // 1. Cross-file aggregation merged `speed` & `isMoving` from PlayerMove.lua into Player!
    assert!(sync.oop.cross_file_merged_members >= 2);
    let player_cls = sync
        .oop
        .synthesized_classes
        .iter()
        .find(|c| c.name == "Player")
        .expect("Player synthesized");
    assert_eq!(player_cls.fields.get("hp").map(String::as_str), Some("integer"));
    assert_eq!(player_cls.fields.get("speed").map(String::as_str), Some("number"));
    assert_eq!(
        player_cls.fields.get("isMoving").map(String::as_str),
        Some("boolean")
    );

    // 2. Call-site inference inferred `attacker: Player` on Battle:Hit;
    //    Duck-typing inferred `unit: Player` on Battle:InspectUnit (unique class with `Move` + `speed`)!
    assert!(sync.static_infer.call_site_inferred_params >= 1);
    assert!(sync.static_infer.duck_type_inferred_params >= 1);
    assert!(sync.static_infer.details.iter().any(|d| {
        d.class_name == "Battle"
            && d.method_name == "Hit"
            && d.param_name == "attacker"
            && d.inferred_type == "Player"
            && d.source == "call_site"
    }));
    assert!(sync.static_infer.details.iter().any(|d| {
        d.class_name == "Battle"
            && d.method_name == "InspectUnit"
            && d.param_name == "unit"
            && d.inferred_type == "Player"
            && d.source == "duck_typing"
    }));

    // 3. String-key rules generated `GetMgr("Bag") -> BagManager` + event literal union!
    assert!(sync.string_rules.generated_overloads >= 1);
    assert_eq!(sync.string_rules.collected_events, 1);

    // 4. Verify `source_index.json` has exact cross-file Go-To-Definition entries
    let idx_json = fs::read_to_string(out_dir.join("source_index.json")).unwrap();
    let idx: SourceIndex = serde_json::from_str(&idx_json).unwrap();
    assert_eq!(
        idx.symbols.get("Player:Move").map(|l| l.file.as_str()),
        Some("src/PlayerMove.lua")
    );
    assert_eq!(
        idx.string_targets.get("GetMgr:Bag").map(|l| l.file.as_str()),
        Some("src/BagManager.lua")
    );

    // 5. Feed ALL generated stubs + zero-annotation Lua files into real `VirtualWorkspace`
    let oop_meta = fs::read_to_string(out_dir.join("oop_meta.d.lua")).unwrap();
    let static_meta = fs::read_to_string(out_dir.join("static_infer_meta.d.lua")).unwrap();
    let string_meta = fs::read_to_string(out_dir.join("string_rules.d.lua")).unwrap();

    let mut ws = VirtualWorkspace::new_with_init_std_lib();
    ws.def_files(vec![
        ("oop_meta.d.lua", &oop_meta),
        ("static_infer_meta.d.lua", &static_meta),
        ("string_rules.d.lua", &string_meta),
        ("Player.lua", player_src),
        ("PlayerMove.lua", player_move_src),
        ("BagManager.lua", bag_mgr_src),
        ("Battle.lua", battle_src),
        ("Main.lua", main_src),
    ]);

    let bag_ty = ws.expr_ty("BAG");
    assert_eq!(ws.humanize_type(bag_ty), "BagManager");
    let bag_cap_ty = ws.expr_ty("BAG_CAP");
    assert_eq!(ws.humanize_type(bag_cap_ty), "integer");
    let att_hp_ty = ws.expr_ty("ATT_HP");
    assert_eq!(ws.humanize_type(att_hp_ty), "integer");
    let att_speed_ty = ws.expr_ty("ATT_SPEED");
    assert_eq!(ws.humanize_type(att_speed_ty), "number");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn explicit_emmy_class_annotation_is_not_duplicated() {
    let root = make_temp_dir("explicit_class");
    fs::write(
        root.join("Annotated.lua"),
        r#"
---@class AnnotatedHero
---@field power number
local AnnotatedHero = class("AnnotatedHero")
return AnnotatedHero
"#,
    )
    .unwrap();

    let out_dir = root.join(".emmy").join("generated");
    let report = synthesize_workspace_oop(&root, &out_dir, &OopSynthConfig::default()).unwrap();
    assert_eq!(report.explicit_annotated_classes, 1);
    assert!(
        report
            .synthesized_classes
            .iter()
            .all(|c| c.name != "AnnotatedHero"),
        "Must not re-emit already annotated class"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn offline_dotnet_dll_cs_source_proto_config_prefab_and_runtime_snapshot() {
    use hao::dotnet::entries::well_known::SystemType;
    use hao::dotnet::entries::{Entry, Field, Method, Param, TypeDef};
    use hao::dotnet::md::streams::tables_stream::{FieldFlags, MethodFlags, TypeAttributes};
    use hao::dotnet::module::{ModuleKind, TargetRuntime};
    use hao::dotnet::signature::{FieldSig, MethodSig, PrimitiveType, TypeSig};
    use hao::Module;

    let root = make_temp_dir("offline_truth_sources");
    fs::create_dir_all(root.join("ProjectSettings")).unwrap();
    fs::create_dir_all(root.join("Library/ScriptAssemblies")).unwrap();
    fs::create_dir_all(root.join("Assets/LuaScripts")).unwrap();
    fs::create_dir_all(root.join("Assets/Scripts")).unwrap();
    fs::create_dir_all(root.join("Assets/UI")).unwrap();
    fs::create_dir_all(root.join("Proto")).unwrap();
    fs::create_dir_all(root.join("Configs")).unwrap();
    fs::create_dir_all(root.join(".emmy")).unwrap();

    fs::write(
        root.join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.42f1\n",
    )
    .unwrap();

    // 1. Synthesize a REAL ECMA-335 `.NET DLL` into `Library/ScriptAssemblies/Assembly-CSharp.dll`
    let mut module = Module::new("Assembly-CSharp", ModuleKind::Dll, TargetRuntime::NetCore(8));
    let obj_ref = module.corlib_type(SystemType::Object).unwrap();
    let combat_td = module.add_type(TypeDef::new(
        TypeAttributes::Public,
        "MyGame",
        "CombatService",
        Some(obj_ref),
    ));
    combat_td.add_field(Field::new(
        FieldFlags::Public | FieldFlags::Static,
        "MaxCritRate",
        FieldSig::new(TypeSig::Primitive(PrimitiveType::R4)),
    ));
    let calc = combat_td.add_method(Method::new(
        MethodFlags::Public | MethodFlags::Static,
        "CalcDamage",
        MethodSig::new_static(TypeSig::INT32, vec![TypeSig::INT32, TypeSig::INT32]),
    ));
    calc.get_mut().params.push(Entry::new(Param::new(1, "atk")));
    calc.get_mut().params.push(Entry::new(Param::new(2, "mult")));
    let dll_bytes = module.write().unwrap();
    fs::write(
        root.join("Library/ScriptAssemblies/Assembly-CSharp.dll"),
        dll_bytes,
    )
    .unwrap();

    // 2. Matching `.cs` source file (provides exact line number for Go-To-Definition!)
    fs::write(
        root.join("Assets/Scripts/CombatService.cs"),
        r#"namespace MyGame
{
    public class CombatService
    {
        public static float MaxCritRate = 0.5f;
        public static int CalcDamage(int atk, int mult)
        {
            return atk * mult;
        }
    }
}
"#,
    )
    .unwrap();

    // 3. Protobuf `.proto`
    fs::write(
        root.join("Proto/login.proto"),
        r#"syntax = "proto3";
package game;

message LoginReq {
    int64 player_id = 1; // Player unique ID
    string token = 2;
    repeated int32 roles = 3;
}
"#,
    )
    .unwrap();

    // 4. Exported Lua Config Table
    fs::write(
        root.join("Configs/Item.lua"),
        r#"return {
    [1001] = { id = 1001, name = "Excalibur", atk = 99 },
    [1002] = { id = 1002, name = "Shield", atk = 10 },
}
"#,
    )
    .unwrap();

    // 5. Unity `.prefab` YAML UI tree
    fs::write(
        root.join("Assets/UI/MainPanel.prefab"),
        r#"%YAML 1.1
%TAG !u! tag:unity3d.com,2011:
--- !u!1 &100
GameObject:
  m_Component:
  - component: {fileID: 101}
  m_Name: Root
--- !u!224 &101
RectTransform:
  m_GameObject: {fileID: 100}
  m_Father: {fileID: 0}
--- !u!1 &200
GameObject:
  m_Component:
  - component: {fileID: 201}
  - component: {fileID: 202}
  m_Name: Btn_Start
--- !u!224 &201
RectTransform:
  m_GameObject: {fileID: 200}
  m_Father: {fileID: 101}
--- !u!114 &202
MonoBehaviour:
  m_OnClick:
    m_PersistentCalls: {}
"#,
    )
    .unwrap();

    // 6. Team-shared offline runtime snapshot (merged via CLI helper)
    let incoming_snap = root.join("ci_snapshot.json");
    fs::write(
        &incoming_snap,
        r#"{
  "schemaVersion": 1,
  "globals": {
    "GlobalEnv": {
      "type": "table",
      "fields": { "channel": "string", "buildNum": "integer" }
    }
  }
}"#,
    )
    .unwrap();
    merge_runtime_snapshot_file(&root, &incoming_snap).unwrap();

    // Run full offline sync!
    let out_dir = root.join(".emmy").join("generated");
    let sync = sync_workspace_metadata(&root, &out_dir, &OopSynthConfig::default(), false, true)
        .unwrap();

    let unity = sync.unity.expect("unity report");
    assert_eq!(unity.scanned_dlls, 1);
    assert!(unity.cs_source_locations >= 2);
    assert_eq!(sync.protos.messages_count, 1);
    assert_eq!(sync.configs.scanned_tables, 1);
    let prefabs = sync.prefabs.expect("prefabs report");
    assert_eq!(prefabs.scanned_prefabs, 1);
    assert!(prefabs.extracted_nodes >= 2);
    assert!(sync.runtime_snapshot.found);
    assert_eq!(sync.runtime_snapshot.globals_count, 1);

    // Check `source_index.json` maps CS.MyGame.CombatService.CalcDamage directly to line 6 of `.cs`!
    let idx: SourceIndex =
        serde_json::from_str(&fs::read_to_string(out_dir.join("source_index.json")).unwrap())
            .unwrap();
    let calc_loc = idx
        .symbols
        .get("CS.MyGame.CombatService.CalcDamage")
        .expect("CS method location indexed");
    assert_eq!(calc_loc.file, "Assets/Scripts/CombatService.cs");
    assert_eq!(calc_loc.line, 6);

    let proto_loc = idx
        .symbols
        .get("game.LoginReq")
        .expect("Proto message indexed");
    assert_eq!(proto_loc.file, "Proto/login.proto");

    let prefab_loc = idx
        .string_targets
        .get("UI:Root/Btn_Start")
        .expect("Prefab UI node indexed");
    assert_eq!(prefab_loc.file, "Assets/UI/MainPanel.prefab");

    // Feed ALL offline-generated `.d.lua` files into `VirtualWorkspace` and verify types!
    let unity_stub = fs::read_to_string(out_dir.join("unity_xlua_scan.d.lua")).unwrap();
    let proto_stub = fs::read_to_string(out_dir.join("proto_meta.d.lua")).unwrap();
    let config_stub = fs::read_to_string(out_dir.join("config_meta.d.lua")).unwrap();
    let prefab_stub = fs::read_to_string(out_dir.join("prefab_ui_meta.d.lua")).unwrap();
    let snap_stub = fs::read_to_string(out_dir.join("runtime_snapshot_meta.d.lua")).unwrap();

    let mut ws = VirtualWorkspace::new_with_init_std_lib();
    ws.def_files(vec![
        ("unity_xlua_scan.d.lua", &unity_stub),
        ("proto_meta.d.lua", &proto_stub),
        ("config_meta.d.lua", &config_stub),
        ("prefab_ui_meta.d.lua", &prefab_stub),
        ("runtime_snapshot_meta.d.lua", &snap_stub),
        (
            "game_logic.lua",
            r#"
DMG = CS.MyGame.CombatService.CalcDamage(10, 2)
CRIT = CS.MyGame.CombatService.MaxCritRate
REQ = pb.decode("game.LoginReq", "")
PID = REQ.player_id
ITEM_ATK = Cfg.Item[1001].atk
BTN = FindUI("Root/Btn_Start")
CHAN = GlobalEnv.channel
"#,
        ),
    ]);

    let dmg_ty = ws.expr_ty("DMG");
    assert_eq!(ws.humanize_type(dmg_ty), "integer");
    let crit_ty = ws.expr_ty("CRIT");
    assert_eq!(ws.humanize_type(crit_ty), "number");
    let req_ty = ws.expr_ty("REQ");
    assert_eq!(ws.humanize_type(req_ty), "game.LoginReq");
    let pid_ty = ws.expr_ty("PID");
    assert_eq!(ws.humanize_type(pid_ty), "integer");
    let atk_ty = ws.expr_ty("ITEM_ATK");
    assert_eq!(ws.humanize_type(atk_ty), "integer");
    let btn_ty = ws.expr_ty("BTN");
    assert_eq!(ws.humanize_type(btn_ty), "CS.UnityEngine.UI.Button");
    let chan_ty = ws.expr_ty("CHAN");
    assert_eq!(ws.humanize_type(chan_ty), "string");
    assert!(ws.has_no_diagnostic(
        DiagnosticCode::UndefinedGlobal,
        "local t = CS.UnityEngine.Time.deltaTime"
    ));

    // Confirm unity-api editor export still disables core fallback cleanly
    fs::create_dir_all(root.join(".emmy/unity-api")).unwrap();
    fs::write(
        root.join(".emmy/unity-api/UnityEngine.d.lua"),
        "---@meta\n---@class CS.UnityEngine.GameObject\n",
    )
    .unwrap();
    let scan2 = scan_unity_xlua(&root, &out_dir).unwrap();
    assert!(!scan2.emitted_core_unity_fallback);

    let det = detect_project(&root);
    let emmyrc = build_recommended_emmyrc(&det);
    assert_eq!(emmyrc["completion"]["autoRequire"], true);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cli_info_and_lsp_stdio_initialize_handshake() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Command, Stdio};

    let bin = env!("CARGO_BIN_EXE_emmy_luals");

    let info_out = Command::new(bin).arg("info").output().expect("run info");
    assert!(info_out.status.success());
    let info_json: serde_json::Value =
        serde_json::from_slice(&info_out.stdout).expect("valid JSON");
    assert_eq!(info_json["name"], "emmy_luals");

    let mut child = Command::new(bin)
        .args(["--editor", "intellij", "--load-stdlib", "false"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emmy_luals");

    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "processId": null,
            "rootUri": null,
            "capabilities": {}
        }
    })
    .to_string();

    {
        let stdin = child.stdin.as_mut().unwrap();
        write!(
            stdin,
            "Content-Length: {}\r\n\r\n{}",
            init_req.len(),
            init_req
        )
        .unwrap();
        stdin.flush().unwrap();
    }

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut content_len: usize = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(len_str) = trimmed.strip_prefix("Content-Length:") {
            content_len = len_str.trim().parse().unwrap();
        }
    }
    assert!(content_len > 0, "Expected non-empty LSP response");
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body).unwrap();
    let resp: serde_json::Value = serde_json::from_slice(&body).expect("valid LSP JSON");
    assert_eq!(resp["id"], 1);
    let caps = &resp["result"]["capabilities"];
    assert!(caps["completionProvider"].is_object());
    assert!(caps["hoverProvider"].is_boolean() || caps["hoverProvider"].is_object());
    assert!(caps["inlayHintProvider"].is_boolean() || caps["inlayHintProvider"].is_object());
    assert!(caps["semanticTokensProvider"].is_object());

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn lua_subfolder_discovers_parent_unity_root_and_relative_cs_paths() {
    let unity_root = make_temp_dir("parent_unity_root");
    let lua_ws = unity_root.join("Product").join("Lua");
    fs::create_dir_all(unity_root.join("ProjectSettings")).unwrap();
    fs::create_dir_all(unity_root.join("Assets/Scripts")).unwrap();
    fs::create_dir_all(&lua_ws).unwrap();

    fs::write(
        unity_root.join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.62f3\n",
    )
    .unwrap();
    fs::write(
        unity_root.join("Assets/Scripts/KTool.cs"),
        r#"namespace Engine.Lib
{
    public class KTool
    {
        public static bool UNITY_WEBGL() { return false; }
    }
}
"#,
    )
    .unwrap();
    fs::write(
        lua_ws.join("init.lua"),
        r#"local KTool = CS.Engine.Lib.KTool
local w = KTool.UNITY_WEBGL()
"#,
    )
    .unwrap();

    let det = detect_project(&lua_ws);
    assert!(det.is_unity_project);
    assert_eq!(det.unity_version.as_deref(), Some("2022.3.62f3"));
    assert!(det.unity_root.is_some());

    let out_dir = lua_ws.join(".emmy").join("generated");
    let sync = sync_workspace_metadata(&lua_ws, &out_dir, &OopSynthConfig::default(), false, false)
        .unwrap();
    let unity = sync.unity.expect("parent unity scanned");
    assert!(unity.cs_source_locations >= 2);

    let idx: SourceIndex =
        serde_json::from_str(&fs::read_to_string(out_dir.join("source_index.json")).unwrap())
            .unwrap();
    let ktool_loc = idx
        .symbols
        .get("CS.Engine.Lib.KTool.UNITY_WEBGL")
        .expect("parent C# method indexed");
    assert_eq!(ktool_loc.file, "../../Assets/Scripts/KTool.cs");
    assert_eq!(ktool_loc.line, 5);

    let _ = fs::remove_dir_all(&unity_root);
}

#[test]
fn many_duplicate_global_function_mocks_index_fast() {
    use std::time::Instant;
    let mut files: Vec<(String, String)> = Vec::new();
    for i in 0..80 {
        files.push((
            format!("Test{}.lua", i),
            format!(
                "function import(p) return {{ id = {} }} end\n\
                 function Class(n) return {{ name = n }} end\n\
                 local M = Class(\"M{}\")\n\
                 local dep = import(\"A\")\n",
                i, i
            ),
        ));
    }
    let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let t0 = Instant::now();
    let mut ws = VirtualWorkspace::new_with_init_std_lib();
    ws.def_files(refs);
    let elapsed = t0.elapsed().as_secs_f64();
    assert!(
        elapsed < 2.0,
        "Duplicate global mocks took {:.3}s (expected < 2.0s)",
        elapsed
    );
}

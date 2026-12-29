use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use emmy_luals::oop_synth::{OopSynthConfig, synthesize_workspace_oop};
use emmy_luals::project_detect::{build_recommended_emmyrc, detect_project};
use emmy_luals::runtime_snapshot::merge_runtime_snapshot_file;
use emmy_luals::source_index::SourceIndex;
use emmy_luals::sync_workspace_metadata;
use emmy_luals::sync_workspace_metadata_with_options;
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

#[test]
fn incremental_sync_meta_cache_hits_and_selective_invalidation() {
    let root = make_temp_dir("incremental_cache");
    fs::create_dir_all(root.join("ProjectSettings")).unwrap();
    fs::create_dir_all(root.join("Assets/Scripts")).unwrap();
    fs::create_dir_all(root.join("Assets/UI")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("proto")).unwrap();

    fs::write(
        root.join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 6000.0.25f1\n",
    )
    .unwrap();
    fs::write(
        root.join("Assets/Scripts/HeroApi.cs"),
        "namespace Game { public class HeroApi { public static int Calc(int x) { return x; } } }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/Hero.lua"),
        "local Hero = class('Hero')\nfunction Hero:ctor() self.hp = 100 end\nfunction Hero:Run() return CS.Game.HeroApi.Calc(self.hp) end\nreturn Hero\n",
    )
    .unwrap();
    fs::write(
        root.join("proto/login.proto"),
        "syntax = \"proto3\";\npackage net;\nmessage LoginReq { int32 uid = 1; }\n",
    )
    .unwrap();

    let out_dir = root.join(".emmy").join("generated");
    let cfg = OopSynthConfig::default();

    // 1. Cold run: zero cache hits
    let r1 = sync_workspace_metadata(&root, &out_dir, &cfg, false, false).unwrap();
    assert!(r1.cache_hits.is_empty(), "Cold run should have no cache hits: {:?}", r1.cache_hits);
    assert!(out_dir.join("oop_meta.d.lua").is_file());
    assert!(out_dir.join("unity_xlua_scan.d.lua").is_file());

    // 2. Warm no-op run: every subsystem hits cache
    let r2 = sync_workspace_metadata(&root, &out_dir, &cfg, false, false).unwrap();
    for expected in ["detection", "oop", "unity", "prefabs", "protos", "configs", "stringRules", "runtimeSnapshot", "staticInfer"] {
        assert!(
            r2.cache_hits.iter().any(|h| h == expected),
            "Expected '{}' in warm cache_hits, got {:?}",
            expected,
            r2.cache_hits
        );
    }
    assert!(!r2.source_index_changed);

    // 3. Edit 1 Lua file (without introducing a new CS namespace): Unity/Prefabs/Protos/Configs remain cached!
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(
        root.join("src/Hero.lua"),
        "local Hero = class('Hero')\nfunction Hero:ctor() self.hp = 200; self.mp = 50 end\nfunction Hero:Run() return CS.Game.HeroApi.Calc(self.hp) end\nreturn Hero\n",
    )
    .unwrap();
    let r3 = sync_workspace_metadata(&root, &out_dir, &cfg, false, false).unwrap();
    assert!(!r3.cache_hits.iter().any(|h| h == "oop"), "Edited Lua file must invalidate oop");
    assert!(r3.cache_hits.iter().any(|h| h == "unity"), "Unity must stay cached on Lua-only edit");
    assert!(r3.cache_hits.iter().any(|h| h == "prefabs"), "Prefabs must stay cached on Lua-only edit");
    assert!(r3.cache_hits.iter().any(|h| h == "protos"), "Protos must stay cached on Lua-only edit");
    let oop_content = fs::read_to_string(out_dir.join("oop_meta.d.lua")).unwrap();
    assert!(oop_content.contains("---@field mp integer"));

    // 4. Delete a generated stub file manually -> cache self-heals automatically
    fs::remove_file(out_dir.join("unity_xlua_scan.d.lua")).unwrap();
    let r4 = sync_workspace_metadata(&root, &out_dir, &cfg, false, false).unwrap();
    assert!(!r4.cache_hits.iter().any(|h| h == "unity"), "Missing output stub must invalidate unity cache");
    assert!(out_dir.join("unity_xlua_scan.d.lua").is_file());

    // 5. Force rebuild (`use_cache = false`)
    let r5 = sync_workspace_metadata_with_options(&root, &out_dir, &cfg, false, false, false).unwrap();
    assert!(r5.cache_hits.is_empty());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cs_xml_docs_hybridclr_puerts_unity6000_and_source_index_owners() {
    let root = make_temp_dir("cs_xml_docs_u6000");
    fs::create_dir_all(root.join("ProjectSettings")).unwrap();
    fs::create_dir_all(root.join("Assets/Scripts")).unwrap();
    fs::create_dir_all(root.join("HybridCLRData/HotUpdateDlls/StandaloneWindows64")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();

    fs::write(
        root.join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 6000.0.25f1\n",
    )
    .unwrap();
    fs::write(
        root.join("Assets/Scripts/CombatUtil.cs"),
        r#"namespace MyGame.Battle
{
    /// <summary>
    /// 战斗核心数值工具类，参考 <see cref="MyGame.Battle.DamageInfo"/>。
    /// </summary>
    [XLua.LuaCallCSharp]
    [Puerts.Typing]
    public class CombatUtil
    {
        /// <summary>全局暴击倍率</summary>
        public static float CritMultiplier = 1.5f;

        /// <summary>
        /// 计算最终暴击伤害值
        /// </summary>
        /// <param name="baseDmg">基础攻击伤害</param>
        /// <param name="isCrit">是否触发暴击</param>
        /// <returns>最终结算伤害</returns>
        [Hotfix]
        public static float CalcDamage(float baseDmg, bool isCrit)
        {
            return isCrit ? baseDmg * CritMultiplier : baseDmg;
        }
    }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/Player.lua"),
        r#"local Player = class("Player")
function Player:ctor()
    self.hp = 100
    self.atk = 25
end
function Player:Strike()
    return CS.MyGame.Battle.CombatUtil.CalcDamage(self.atk, true)
end
return Player
"#,
    )
    .unwrap();

    let out_dir = root.join(".emmy").join("generated");
    let report = sync_workspace_metadata(&root, &out_dir, &OopSynthConfig::default(), false, false)
        .unwrap();
    assert_eq!(report.detection.unity_version.as_deref(), Some("6000.0.25f1"));

    let unity_stub = fs::read_to_string(out_dir.join("unity_xlua_scan.d.lua")).unwrap();
    assert!(
        unity_stub.contains("--- 战斗核心数值工具类，参考 `MyGame.Battle.DamageInfo`。"),
        "Missing C# class XML summary in stub:\n{}",
        unity_stub
    );
    assert!(
        unity_stub.contains("---@field CritMultiplier number 全局暴击倍率"),
        "Missing C# field XML summary in stub:\n{}",
        unity_stub
    );
    assert!(
        unity_stub.contains("--- 计算最终暴击伤害值"),
        "Missing C# method XML summary in stub:\n{}",
        unity_stub
    );
    assert!(
        unity_stub.contains("---@param baseDmg number 基础攻击伤害"),
        "Missing C# @param XML doc in stub:\n{}",
        unity_stub
    );
    assert!(
        unity_stub.contains("---@return number 最终结算伤害"),
        "Missing C# @return XML doc in stub:\n{}",
        unity_stub
    );

    let idx: SourceIndex =
        serde_json::from_str(&fs::read_to_string(out_dir.join("source_index.json")).unwrap())
            .unwrap();
    let strike_locs = idx.member_index.get("Strike").expect("Strike indexed");
    assert_eq!(strike_locs[0].owner.as_deref(), Some("Player"));
    let player_members = idx.class_members.get("Player").expect("Player class_members");
    assert!(player_members.iter().any(|m| m == "hp"));
    assert!(player_members.iter().any(|m| m == "Strike"));
    let cs_members = idx
        .class_members
        .get("CS.MyGame.Battle.CombatUtil")
        .expect("CS class_members");
    assert!(cs_members.iter().any(|m| m == "CalcDamage"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn auto_discovers_high_frequency_string_key_and_event_rules() {
    let root = make_temp_dir("auto_rules_detect");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/App.lua"),
        r#"local util = require("Util")
print("boot")
print("ready")
local d1 = UIMgr:Open("MainDialog")
local d2 = UIMgr:Open("ShopDialog")
local d3 = UIMgr:Open("BagDialog")
local s1 = ServiceMgr.Get("Inventory")
local s2 = ServiceMgr.Get("Match")
EventBus.Emit("ON_LOGIN", 1)
EventBus.Emit("ON_LOGOUT", 2)
"#,
    )
    .unwrap();

    let det = detect_project(&root);
    let ui_rule = det
        .suggested_string_rules
        .iter()
        .find(|r| r.call == "UIMgr:Open")
        .expect("UIMgr:Open suggested");
    assert_eq!(ui_rule.hit_count, 3);
    assert!(ui_rule.sample_keys.iter().any(|k| k == "MainDialog"));

    let svc_rule = det
        .suggested_string_rules
        .iter()
        .find(|r| r.call == "ServiceMgr.Get")
        .expect("ServiceMgr.Get suggested");
    assert_eq!(svc_rule.hit_count, 2);
    assert!(svc_rule.target_templates.iter().any(|t| t == "{Key}Service"));

    assert!(
        det.suggested_event_calls.iter().any(|e| e == "EventBus.Emit"),
        "EventBus.Emit should be detected as event call: {:?}",
        det.suggested_event_calls
    );
    assert!(
        !det.suggested_string_rules
            .iter()
            .any(|r| r.call == "print" || r.call == "require"),
        "Builtins must not be suggested as string rules"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn lsp_end_to_end_call_hierarchy_implementation_rename_and_cs_hover() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Command, Stdio};

    let root = make_temp_dir("lsp_e2e_features");
    fs::create_dir_all(root.join("ProjectSettings")).unwrap();
    fs::create_dir_all(root.join("Assets/Scripts")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();

    fs::write(
        root.join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 6000.0.25f1\n",
    )
    .unwrap();
    fs::write(
        root.join("Assets/Scripts/CombatUtil.cs"),
        r#"namespace MyGame
{
    [XLua.LuaCallCSharp]
    public class CombatUtil
    {
        /// <summary>计算暴击伤害</summary>
        public static float CalcDamage(float baseDmg) { return baseDmg * 2.0f; }
    }
}
"#,
    )
    .unwrap();

    let animal_path = root.join("src/Animal.lua");
    let animal_src = r#"---@class Animal
---@field Speak fun(self: Animal): string
local Animal = {}

function Animal:Speak()
    return "..."
end

return Animal
"#;
    fs::write(&animal_path, animal_src).unwrap();

    let dog_path = root.join("src/Dog.lua");
    let dog_src = r#"local Animal = require("Animal")

---@class Dog : Animal
local Dog = setmetatable({}, { __index = Animal })

function Dog:Speak()
    return "woof"
end

function Dog:Greet()
    local s = self:Speak()
    local dmg = CS.MyGame.CombatUtil.CalcDamage(10)
    return s, dmg
end

return Dog
"#;
    fs::write(&dog_path, dog_src).unwrap();

    let main_path = root.join("src/Main.lua");
    let main_src = r#"local Dog = require("Dog")

local function RunScene()
    return Dog:Greet()
end

RunScene()
"#;
    fs::write(&main_path, main_src).unwrap();

    let out_dir = root.join(".emmy").join("generated");
    sync_workspace_metadata(&root, &out_dir, &OopSynthConfig::default(), false, true).unwrap();

    let bin = env!("CARGO_BIN_EXE_emmy_luals");
    let mut child = Command::new(bin)
        .args(["--editor", "intellij", "--log-level", "error"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn emmy_luals");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let send_msg = |stdin: &mut std::process::ChildStdin, val: serde_json::Value| {
        let body = serde_json::to_string(&val).unwrap();
        let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        stdin.write_all(frame.as_bytes()).unwrap();
        stdin.flush().unwrap();
    };

    let read_response_for_id = |reader: &mut BufReader<std::process::ChildStdout>,
                                stdin: &mut std::process::ChildStdin,
                                target_id: i64|
     -> serde_json::Value {
        loop {
            let mut content_len: usize = 0;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap();
                assert!(n > 0, "Unexpected EOF waiting for LSP response {}", target_id);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some(len_str) = trimmed.strip_prefix("Content-Length:") {
                    content_len = len_str.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; content_len];
            reader.read_exact(&mut body).unwrap();
            let msg: serde_json::Value = serde_json::from_slice(&body).unwrap();
            // Answer server-to-client requests (`workspace/configuration`, `client/registerCapability`, etc.)
            if let Some(method) = msg.get("method").and_then(|m| m.as_str()) {
                if let Some(req_id) = msg.get("id") {
                    let result = if method == "workspace/configuration" {
                        let count = msg["params"]["items"].as_array().map(|a| a.len()).unwrap_or(1);
                        serde_json::Value::Array(vec![serde_json::Value::Null; count])
                    } else {
                        serde_json::Value::Null
                    };
                    send_msg(
                        stdin,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": result
                        }),
                    );
                }
                continue;
            }
            if msg.get("id").and_then(|v| v.as_i64()) == Some(target_id) {
                return msg;
            }
        }
    };

    let to_uri = |p: &PathBuf| -> String {
        let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
        let posix = canon.to_string_lossy().replace('\\', "/");
        if posix.starts_with('/') {
            format!("file://{}", posix)
        } else {
            format!("file:///{}", posix)
        }
    };

    let root_uri = to_uri(&root);
    let animal_uri = to_uri(&animal_path);
    let dog_uri = to_uri(&dog_path);
    let main_uri = to_uri(&main_path);

    send_msg(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": null,
                "rootUri": root_uri,
                "workspaceFolders": [{ "uri": root_uri, "name": "test" }],
                "capabilities": {
                    "workspace": {
                        "configuration": false
                    }
                }
            }
        }),
    );
    let init_resp = read_response_for_id(&mut reader, &mut stdin, 1);
    let caps = &init_resp["result"]["capabilities"];
    assert!(caps["callHierarchyProvider"].is_boolean() || caps["callHierarchyProvider"].is_object());
    assert!(caps["implementationProvider"].is_boolean() || caps["implementationProvider"].is_object());
    assert!(caps["renameProvider"].is_boolean() || caps["renameProvider"].is_object());

    send_msg(&mut stdin, serde_json::json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));
    for (uri, txt) in [(&animal_uri, animal_src), (&dog_uri, dog_src), (&main_uri, main_src)] {
        send_msg(
            &mut stdin,
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": { "uri": uri, "languageId": "lua", "version": 1, "text": txt }
                }
            }),
        );
    }

    // 1. Hover over `CS.MyGame.CombatUtil.CalcDamage` (retry briefly while initial library load completes)
    //    Verifies C# XML doc comment `计算暴击伤害` flows end-to-end into live LSP hover!
    let mut hover_text = String::new();
    let mut last_hover_resp = serde_json::Value::Null;
    for attempt in 0..10 {
        let req_id = 20 + attempt;
        send_msg(
            &mut stdin,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "textDocument/hover",
                "params": {
                    "textDocument": { "uri": dog_uri },
                    "position": { "line": 11, "character": 40 }
                }
            }),
        );
        last_hover_resp = read_response_for_id(&mut reader, &mut stdin, req_id);
        hover_text = last_hover_resp["result"]["contents"]["value"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if hover_text.contains("计算暴击伤害") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert!(
        hover_text.contains("计算暴击伤害"),
        "Expected C# XML doc in LSP hover, got: {:?}",
        last_hover_resp
    );

    // 2. Call Hierarchy on `Dog:Greet` -> incoming call from `Main.lua` (`RunScene`)!
    send_msg(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/prepareCallHierarchy",
            "params": {
                "textDocument": { "uri": dog_uri },
                "position": { "line": 9, "character": 14 }
            }
        }),
    );
    let prep_ch = read_response_for_id(&mut reader, &mut stdin, 3);
    let items = prep_ch["result"].as_array().expect("call hierarchy items");
    assert!(!items.is_empty(), "Expected prepareCallHierarchy item for Dog:Greet");

    send_msg(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "callHierarchy/incomingCalls",
            "params": { "item": items[0] }
        }),
    );
    let incoming = read_response_for_id(&mut reader, &mut stdin, 4);
    let incoming_str = incoming.to_string();
    assert!(
        incoming_str.contains("Main.lua") || incoming_str.contains("RunScene"),
        "Expected incoming call from Main.lua/RunScene, got: {}",
        incoming_str
    );

    // 3. Go To Implementation on `---@field Speak` -> resolves concrete `function Animal:Speak()` (line 4)!
    send_msg(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "textDocument/implementation",
            "params": {
                "textDocument": { "uri": animal_uri },
                "position": { "line": 1, "character": 12 }
            }
        }),
    );
    let impl_resp = read_response_for_id(&mut reader, &mut stdin, 5);
    let impl_arr = impl_resp["result"].as_array().expect("implementation array");
    assert!(
        impl_arr.iter().any(|loc| loc["range"]["start"]["line"] == 4),
        "Expected Go To Implementation on @field Speak to include line 4 function impl, got: {}",
        impl_resp
    );

    // 4. Cross-file Rename (`Shift+F6`) of `Dog:Greet` -> `Dog:SayHello` edits BOTH Dog.lua and Main.lua!
    send_msg(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "textDocument/rename",
            "params": {
                "textDocument": { "uri": dog_uri },
                "position": { "line": 9, "character": 14 },
                "newName": "SayHello"
            }
        }),
    );
    let rename_resp = read_response_for_id(&mut reader, &mut stdin, 6);
    let rename_str = rename_resp.to_string();
    assert!(
        rename_str.contains("Dog.lua") && rename_str.contains("Main.lua") && rename_str.contains("SayHello"),
        "Expected cross-file rename workspace edit across Dog.lua and Main.lua, got: {}",
        rename_str
    );

    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cs_injected_lua_globals_and_nested_cs_class_no_false_diagnostics() {
    use hao::dotnet::entries::well_known::SystemType;
    use hao::dotnet::entries::{Field, Method, TypeDef, TypeDefOrRef};
    use hao::dotnet::md::streams::tables_stream::{FieldFlags, MethodFlags, TypeAttributes};
    use hao::dotnet::module::{ModuleKind, TargetRuntime};
    use hao::dotnet::signature::{FieldSig, MethodSig, TypeSig};
    use hao::Module;

    let root = make_temp_dir("cs_lua_globals");
    fs::create_dir_all(root.join("ProjectSettings")).unwrap();
    fs::create_dir_all(root.join("Library/ScriptAssemblies")).unwrap();
    fs::create_dir_all(root.join("Assets/Engine/Engine.Modules")).unwrap();
    fs::create_dir_all(root.join("Assets/Game.Native")).unwrap();
    fs::create_dir_all(root.join("Assets/LuaScripts")).unwrap();
    fs::write(
        root.join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.42f1\n",
    )
    .unwrap();

    // Synthesize a .NET DLL with outer `Engine.Modules.LuaModule` and nested `SplitPreloadState`
    let mut module = Module::new("Assembly-CSharp", ModuleKind::Dll, TargetRuntime::NetCore(8));
    let obj_ref = module.corlib_type(SystemType::Object).unwrap();
    let lm_td = module.add_type(TypeDef::new(
        TypeAttributes::Public,
        "Engine.Modules",
        "LuaModule",
        Some(obj_ref.clone()),
    ));
    let lm_sig = TypeSig::Class(TypeDefOrRef::TypeDef(lm_td.clone()));
    lm_td.add_field(Field::new(
        FieldFlags::Public | FieldFlags::Static,
        "Instance",
        FieldSig::new(lm_sig),
    ));
    lm_td.add_method(Method::new(
        MethodFlags::Public,
        "PrepareBundleForReload",
        MethodSig::new_instance(TypeSig::OBJECT, vec![]),
    ));
    let nested_td = module.add_type(TypeDef::new(
        TypeAttributes::NestedPublic,
        "",
        "SplitPreloadState",
        Some(obj_ref),
    ));
    lm_td.get_mut().nested_types.push(nested_td);
    fs::write(
        root.join("Library/ScriptAssemblies/Assembly-CSharp.dll"),
        module.write().unwrap(),
    )
    .unwrap();

    // C# files injecting Lua globals via every common pattern
    fs::write(
        root.join("Assets/Engine/Engine.Modules/LuaModule.cs"),
        r#"using System.Collections;
namespace Engine.Modules
{
    public class LuaModule
    {
        public static LuaModule Instance;
        public void Setup(dynamic _luaEnv, System.IntPtr L)
        {
            _luaEnv?.AddBuildin("cjson", Lua.LoadCJson);
            Lua.lua_pushstdcallcfunction(L, LuaImport);
            Lua.xlua_setglobal(L, "import");
            Lua.xlua_setglobal(L, "print");
            // 全平台统一走分片包，保留该全局开关供 Lua 侧识别
            _luaEnv.Global.Set("HAS_LUA_SPLIT_BUNDLE", true);
            _luaEnv.Global.Set<string, int>("LUA_BUILD_NUM", GetBuildNum());
            _luaEnv.Global.SetInPath("HostFlags.IsBeta", true);
            _luaEnv.Global["CUSTOM_CHANNEL"] = "cn";
            luaState.SetGlobal("TOLUA_STYLE_VER", 2);
            // Must NOT be extracted as Lua globals!
            Shader.SetGlobalFloat("DAY_NIGHT", 1f);
            s_CommandBuffer.SetGlobalVector("FLIP_Y", v);
        }
        public IEnumerator PrepareBundleForReload() { yield break; }
    }
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("Assets/Game.Native/Game.cs"),
        r#"namespace Game.Native
{
    public class Game
    {
        public const string DirectConstKey = "DIRECT_CONST_FLAG";
        public void Boot(dynamic luaEnv)
        {
            luaEnv.Global.Set("NEW_START_FLOW", true); // 添加一个新的启动流程
            luaEnv.Global.Set(DirectConstKey, false);
        }
    }
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("Assets/Game.Native/DeviceABTest.cs"),
        r#"namespace Game.Native
{
    public static class DeviceABTest
    {
        public const string StartupHideSplashImageLuaKey = "AB_STARTUP_HIDE_SPLASH_IMAGE";

        public static void SyncToLua(string luaGlobalKey, string group)
        {
            LuaModule.Instance.XLuaEnv.Global.Set(luaGlobalKey, group);
        }
    }

    public class MiniGameStarting
    {
        void Run(string abGroup)
        {
            DeviceABTest.SyncToLua(DeviceABTest.StartupHideSplashImageLuaKey, abGroup);
        }
    }
}
"#,
    )
    .unwrap();

    let out_dir = root.join(".emmy").join("generated");
    let sync = sync_workspace_metadata(&root, &out_dir, &OopSynthConfig::default(), false, false)
        .unwrap();
    let unity = sync.unity.expect("unity scan report");
    assert!(
        unity.cs_lua_globals >= 9,
        "Expected at least 9 extracted C# Lua globals, got {}",
        unity.cs_lua_globals
    );

    let unity_stub = fs::read_to_string(out_dir.join("unity_xlua_scan.d.lua")).unwrap();
    // 1. All C# globals present with docs & markers
    assert!(unity_stub.contains("HAS_LUA_SPLIT_BUNDLE = nil"));
    assert!(unity_stub.contains("全平台统一走分片包"));
    assert!(unity_stub.contains("NEW_START_FLOW = nil"));
    assert!(unity_stub.contains("添加一个新的启动流程"));
    assert!(unity_stub.contains("LUA_BUILD_NUM = nil"));
    assert!(unity_stub.contains("HostFlags.IsBeta = nil"));
    assert!(unity_stub.contains("CUSTOM_CHANNEL = nil"));
    assert!(unity_stub.contains("TOLUA_STYLE_VER = nil"));
    assert!(unity_stub.contains("DIRECT_CONST_FLAG = nil"));
    assert!(unity_stub.contains("AB_STARTUP_HIDE_SPLASH_IMAGE = nil"));
    assert!(unity_stub.contains("function import(...) end"));
    assert!(unity_stub.contains("cjson = {}"));
    assert!(unity_stub.contains("xlua = {}"));

    // 2. False positives excluded (Shader.SetGlobalFloat / CommandBuffer / Lua builtin `print`)
    assert!(!unity_stub.contains("DAY_NIGHT"));
    assert!(!unity_stub.contains("FLIP_Y"));
    assert!(!unity_stub.contains("\nprint ="));

    // 3. Outer class `CS.Engine.Modules.LuaModule` with nested `SplitPreloadState` must be declared ONCE!
    assert_eq!(
        unity_stub.matches("CS.Engine.Modules.LuaModule = {}").count(),
        1,
        "Outer C# class with nested types must not be declared twice as plain table + @class"
    );

    // 4. `source_index.json` points directly to the `.cs` definition lines
    let idx: SourceIndex =
        serde_json::from_str(&fs::read_to_string(out_dir.join("source_index.json")).unwrap())
            .unwrap();
    let split_loc = idx
        .symbols
        .get("HAS_LUA_SPLIT_BUNDLE")
        .expect("HAS_LUA_SPLIT_BUNDLE indexed");
    assert_eq!(split_loc.file, "Assets/Engine/Engine.Modules/LuaModule.cs");
    assert_eq!(split_loc.line, 14);
    let ab_loc = idx
        .symbols
        .get("AB_STARTUP_HIDE_SPLASH_IMAGE")
        .expect("AB_STARTUP_HIDE_SPLASH_IMAGE indexed via SyncToLua wrapper");
    assert_eq!(ab_loc.file, "Assets/Game.Native/DeviceABTest.cs");

    // 5. Real `VirtualWorkspace` check: ZERO undefined-global & ZERO need-check-nil warnings!
    let mut ws = VirtualWorkspace::new_with_init_std_lib();
    ws.def_files(vec![
        ("unity_xlua_scan.d.lua", &unity_stub),
        (
            "GameStartInit.lua",
            r#"
if HAS_LUA_SPLIT_BUNDLE == true then
    coroutine.yield(CS.Engine.Modules.LuaModule.Instance:PrepareBundleForReload())
end
if not NEW_START_FLOW or DIRECT_CONST_FLAG == false then
    local mod = import("Game.Entry")
    local encoded = cjson.encode({ ok = true, ver = TOLUA_STYLE_VER, build = LUA_BUILD_NUM })
    xlua.private_accessible(CS.Engine.Modules.LuaModule)
    local _ = mod
    local _2 = encoded
end
if AB_STARTUP_HIDE_SPLASH_IMAGE == "B" and HostFlags.IsBeta and CUSTOM_CHANNEL == "cn" then
    return true
end
"#,
        ),
    ]);

    for (expr, expected) in [
        ("HAS_LUA_SPLIT_BUNDLE", "boolean"),
        ("NEW_START_FLOW", "boolean"),
        ("LUA_BUILD_NUM", "integer"),
        ("CUSTOM_CHANNEL", "string"),
        ("TOLUA_STYLE_VER", "integer"),
        ("AB_STARTUP_HIDE_SPLASH_IMAGE", "string"),
        ("HostFlags.IsBeta", "boolean"),
    ] {
        let ty = ws.expr_ty(expr);
        assert_eq!(ws.humanize_type(ty), expected, "unexpected type for {}", expr);
    }

    assert!(ws.has_no_diagnostic(
        DiagnosticCode::UndefinedGlobal,
        "if HAS_LUA_SPLIT_BUNDLE == true then return NEW_START_FLOW, AB_STARTUP_HIDE_SPLASH_IMAGE, cjson.null, xlua.hotfix end"
    ));
    assert!(ws.has_no_diagnostic(
        DiagnosticCode::UndefinedGlobal,
        "if HAS_LUA_SPLIT_BUNDLE == nil or not NEW_START_FLOW then return import('Game.Entry') end"
    ));
    assert!(ws.has_no_diagnostic(
        DiagnosticCode::NeedCheckNil,
        "local r = CS.Engine.Modules.LuaModule.Instance:PrepareBundleForReload(); return r"
    ));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn prefab_lua_outlet_zero_annotation_fields_non_cs_aliases_and_cs_getter_fix() {
    let root = make_temp_dir("prefab_outlet_binding");
    fs::create_dir_all(root.join("ProjectSettings")).unwrap();
    fs::create_dir_all(root.join("Assets/Engine/Engine.UI")).unwrap();
    fs::create_dir_all(root.join("Assets/Engine/Engine.Http")).unwrap();
    fs::create_dir_all(root.join("Assets/Game.Native/Common")).unwrap();
    fs::create_dir_all(root.join("Assets/UI")).unwrap();
    fs::create_dir_all(root.join("Product/Lua/Game/Entry")).unwrap();
    fs::write(
        root.join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.42f1\n",
    )
    .unwrap();

    // C# UI controller + CustomText + single-line property getter (`return (long)...`)
    fs::write(
        root.join("Assets/Engine/Engine.UI/UILuaDialog.cs"),
        r#"namespace Engine.UI
{
    public class UILuaDialog
    {
        public string UILuaPath;
        public void CloseSelf() {}
    }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("Assets/Engine/Engine.UI/UILuaDialog.cs.meta"),
        "fileFormatVersion: 2\nguid: 48bf1bde8767f4eb9b04eed90f8109d0\n",
    )
    .unwrap();
    fs::write(
        root.join("Assets/Game.Native/Common/CustomText.cs"),
        r#"using UnityEngine.UI;
public class CustomText : Text
{
    public int VisibleLines { get; private set; }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("Assets/Engine/Engine.Http/TimeZoneUtils.cs"),
        r#"namespace Engine.Http
{
    public static class TimeZoneUtils
    {
        public static long UtcSeconds { get { return (long)(100 + 200); } }
    }
}
"#,
    )
    .unwrap();

    // Unity `.prefab` with `LuaOutlet` (`outletInfos`) + `UILuaDialog` (`UILuaPath`) on same GameObject
    fs::write(
        root.join("Assets/UI/GameInit.prefab"),
        r#"%YAML 1.1
%TAG !u! tag:unity3d.com,2011:
--- !u!1 &100
GameObject:
  m_Component:
  - component: {fileID: 101}
  - component: {fileID: 102}
  - component: {fileID: 103}
  m_Name: GameInit
--- !u!224 &101
RectTransform:
  m_GameObject: {fileID: 100}
  m_Father: {fileID: 0}
--- !u!114 &102
MonoBehaviour:
  m_GameObject: {fileID: 100}
  outletInfos:
  - Name: Slider
    ComponentType: UnityEngine.UI.Slider
    TargetObject: {fileID: 201}
  - Name: LocalVersionTxt
    ComponentType: TMPro.TextMeshProUGUI
    TargetObject: {fileID: 202}
  - Name: TxtState
    ComponentType: CustomText
    TargetObject: {fileID: 203}
  - Name: UpdateBottom
    ComponentType: UnityEngine.RectTransform
    TargetObject: {fileID: 204}
--- !u!114 &103
MonoBehaviour:
  m_GameObject: {fileID: 100}
  m_Script: {fileID: 11500000, guid: 48bf1bde8767f4eb9b04eed90f8109d0, type: 3}
  UILuaPath: Game.Entry.GameStartInit
"#,
    )
    .unwrap();

    // ZERO `---@field` annotations on `GameStartInit`!
    let game_start_src = r#"
local GameStartInit = Class("GameStartInit")

function GameStartInit:OnShow()
    SLIDER_VAL = self.Slider.value
    VER_TXT = self.LocalVersionTxt.text
    VISIBLE_LINES = self.TxtState.VisibleLines
    TXT_STR = self.TxtState.text
    BOTTOM_SIZE = self.UpdateBottom.sizeDelta
    CTRL_PATH = self.controller.UILuaPath
end

return GameStartInit
"#;
    // Legacy file WITH old-style non-`CS.` annotations AND bound to a Prefab LuaOutlet:
    // already-declared fields must NOT cause `duplicate-doc-field`, while new Prefab fields
    // (`NewAddedBtn`) NOT yet annotated in Lua are seamlessly supplemented!
    let legacy_src = r#"
---@class LegacyDialog
---@field LocalVersionTxt TMPro.TextMeshProUGUI
---@field Slider UnityEngine.UI.Slider
---@field TxtState CustomText
---@field UpdateBottom UnityEngine.RectTransform
---@field controller Engine.UI.UILuaDialog
local LegacyDialog = Class("LegacyDialog")

function LegacyDialog:Check()
    LEGACY_NEW_BTN = self.NewAddedBtn.interactable
end

return LegacyDialog
"#;

    fs::write(
        root.join("Assets/UI/LegacyDialog.prefab"),
        r#"%YAML 1.1
%TAG !u! tag:unity3d.com,2011:
--- !u!1 &100
GameObject:
  m_Component:
  - component: {fileID: 102}
  - component: {fileID: 103}
  m_Name: LegacyDialog
--- !u!114 &102
MonoBehaviour:
  m_GameObject: {fileID: 100}
  outletInfos:
  - Name: Slider
    ComponentType: UnityEngine.UI.Slider
  - Name: NewAddedBtn
    ComponentType: UnityEngine.UI.Button
--- !u!114 &103
MonoBehaviour:
  m_GameObject: {fileID: 100}
  m_Script: {fileID: 11500000, guid: 48bf1bde8767f4eb9b04eed90f8109d0, type: 3}
  UILuaPath: Game.Entry.LegacyDialog
"#,
    )
    .unwrap();

    let lua_root = root.join("Product/Lua");
    fs::write(lua_root.join("Game/Entry/GameStartInit.lua"), game_start_src).unwrap();
    fs::write(lua_root.join("Game/Entry/LegacyDialog.lua"), legacy_src).unwrap();

    let out_dir = lua_root.join(".emmy").join("generated");
    let sync = sync_workspace_metadata(&lua_root, &out_dir, &OopSynthConfig::default(), false, false)
        .unwrap();

    let prefabs = sync.prefabs.expect("prefabs report");
    assert_eq!(prefabs.bound_lua_classes, 2);
    assert_eq!(prefabs.bound_outlet_fields, 6);

    let prefab_stub = fs::read_to_string(out_dir.join("prefab_ui_meta.d.lua")).unwrap();
    let unity_stub = fs::read_to_string(out_dir.join("unity_xlua_scan.d.lua")).unwrap();
    let oop_stub = fs::read_to_string(out_dir.join("oop_meta.d.lua")).unwrap();

    // 1. Single-line C# property getter must NOT produce `.return()` syntax error!
    assert!(!unity_stub.contains(".return("), "Must not emit invalid `.return()` method");
    assert!(unity_stub.contains("---@field UtcSeconds integer"));
    // 2. Non-CS aliases emitted for Unity UI & project C# types
    assert!(unity_stub.contains("---@alias UnityEngine.RectTransform CS.UnityEngine.RectTransform"));
    assert!(unity_stub.contains("---@alias UnityEngine.UI.Slider CS.UnityEngine.UI.Slider"));
    assert!(unity_stub.contains("---@alias TMPro.TextMeshProUGUI CS.TMPro.TextMeshProUGUI"));
    assert!(unity_stub.contains("---@alias CustomText CS.CustomText"));
    assert!(unity_stub.contains("---@alias Engine.UI.UILuaDialog CS.Engine.UI.UILuaDialog"));

    // 3. `source_index.json` maps `GameStartInit.UpdateBottom` directly to `GameInit.prefab` line 27!
    let idx: SourceIndex =
        serde_json::from_str(&fs::read_to_string(out_dir.join("source_index.json")).unwrap())
            .unwrap();
    let outlet_loc = idx
        .symbols
        .get("GameStartInit.UpdateBottom")
        .expect("LuaOutlet field indexed in source_index");
    assert!(outlet_loc.file.ends_with("Assets/UI/GameInit.prefab"));
    assert_eq!(outlet_loc.line, 27);

    // 4. Real `VirtualWorkspace` verifies ZERO-annotation LuaOutlet field inference,
    //    partial supplementation on LegacyDialog, AND ZERO yellow doc warnings!
    let mut ws = VirtualWorkspace::new_with_init_std_lib();
    ws.def_files(vec![
        ("unity_xlua_scan.d.lua", &unity_stub),
        ("oop_meta.d.lua", &oop_stub),
        ("prefab_ui_meta.d.lua", &prefab_stub),
        ("GameStartInit.lua", game_start_src),
        ("LegacyDialog.lua", legacy_src),
    ]);

    for (expr, expected) in [
        ("SLIDER_VAL", "number"),
        ("VER_TXT", "string"),
        ("VISIBLE_LINES", "integer"),
        ("TXT_STR", "string"),
        ("BOTTOM_SIZE", "CS.UnityEngine.Vector2"),
        ("CTRL_PATH", "string"),
        ("LEGACY_NEW_BTN", "boolean"),
    ] {
        let ty = ws.expr_ty(expr);
        assert_eq!(ws.humanize_type(ty), expected, "unexpected type for {}", expr);
    }

    assert!(ws.has_no_diagnostic(
        DiagnosticCode::TypeNotFound,
        r#"
---@type UnityEngine.RectTransform
local a
---@type TMPro.TextMeshProUGUI
local b
---@type UnityEngine.UI.Slider
local c
---@type CustomText
local d
---@type Engine.UI.UILuaDialog
local e
return a, b, c, d, e
"#
    ));
    // Verify `LegacyDialog.lua` (which kept its old `---@field Slider` annotations while also
    // bound to a Prefab LuaOutlet) has ZERO `duplicate-doc-field` and ZERO `type-not-found`!
    let mut ws_legacy = VirtualWorkspace::new_with_init_std_lib();
    ws_legacy.def_files(vec![
        ("unity_xlua_scan.d.lua", &unity_stub),
        ("oop_meta.d.lua", &oop_stub),
        ("prefab_ui_meta.d.lua", &prefab_stub),
    ]);
    assert!(ws_legacy.has_no_diagnostic(DiagnosticCode::DuplicateDocField, legacy_src));
    assert!(ws_legacy.has_no_diagnostic(DiagnosticCode::TypeNotFound, legacy_src));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn local_helper_self_inference_import_auto_require_and_prefab_variant_overrides() {
    let root = make_temp_dir("pro_ide_upgrades");
    fs::create_dir_all(root.join("ProjectSettings")).unwrap();
    fs::create_dir_all(root.join("Assets/UI")).unwrap();
    fs::create_dir_all(root.join("Product/Lua/Game")).unwrap();
    fs::write(
        root.join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.42f1\n",
    )
    .unwrap();

    // 1. Base Prefab + Prefab Variant (`!u!1001`) overriding `UILuaPath` and `outletInfos`!
    fs::write(
        root.join("Assets/UI/BasePopup.prefab"),
        r#"%YAML 1.1
%TAG !u! tag:unity3d.com,2011:
--- !u!1 &100
GameObject:
  m_Component:
  - component: {fileID: 102}
  - component: {fileID: 103}
  m_Name: BasePopup
--- !u!114 &102
MonoBehaviour:
  m_GameObject: {fileID: 100}
  outletInfos:
  - Name: CloseBtn
    ComponentType: UnityEngine.UI.Button
--- !u!114 &103
MonoBehaviour:
  m_GameObject: {fileID: 100}
  UILuaPath: Game.BasePopup
"#,
    )
    .unwrap();
    fs::write(
        root.join("Assets/UI/BasePopup.prefab.meta"),
        "fileFormatVersion: 2\nguid: aaaa1111bbbb2222cccc3333dddd4444\n",
    )
    .unwrap();
    fs::write(
        root.join("Assets/UI/SpecialPopupVariant.prefab"),
        r#"%YAML 1.1
%TAG !u! tag:unity3d.com,2011:
--- !u!1001 &500
PrefabInstance:
  m_Modification:
    m_Modifications:
    - target: {fileID: 103, guid: aaaa1111bbbb2222cccc3333dddd4444, type: 3}
      propertyPath: UILuaPath
      value: Game.SpecialPopup
    - target: {fileID: 102, guid: aaaa1111bbbb2222cccc3333dddd4444, type: 3}
      propertyPath: outletInfos.Array.data[1].Name
      value: SpecialSlider
    - target: {fileID: 102, guid: aaaa1111bbbb2222cccc3333dddd4444, type: 3}
      propertyPath: outletInfos.Array.data[1].ComponentType
      value: UnityEngine.UI.Slider
  m_SourcePrefab: {fileID: 100100000, guid: aaaa1111bbbb2222cccc3333dddd4444, type: 3}
"#,
    )
    .unwrap();

    // 2. Lua files heavily using `import(...)` + `local function _Helper(self)` private helpers!
    let view_src = r#"
local SpecialPopup = Class("SpecialPopup")

---@return integer
function SpecialPopup:GetSessionId()
    return 42
end

function SpecialPopup:Show()
    VAR_BTN = self.CloseBtn.interactable
    VAR_SLIDER = self.SpecialSlider.value
end

return SpecialPopup
"#;
    let updater_src = r#"
local A = import("Game.ModA")
local B = import("Game.ModB")
local C = import("Game.ModC")
local D = import("Game.ModD")
local E = import("Game.ModE")
local F = import("Game.ModF")

---@class UpdaterService
local UpdaterService = Class("UpdaterService")

function UpdaterService:__init(view)
    ---@type SpecialPopup
    self.startView = view
    self.retryCount = 3
end

-- Unannotated `local function _Helper(self)` must auto-infer `self: UpdaterService`!
local function _GetStartupSessionId(self)
    HELPER_RETRY = self.retryCount
    HELPER_VIEW = self.startView
    HELPER_DIRECT = self.startView:GetSessionId()
    return self.startView:GetSessionId()
end

function UpdaterService:Run()
    HELPER_SID = _GetStartupSessionId(self)
end

return UpdaterService
"#;

    let lua_root = root.join("Product/Lua");
    fs::write(lua_root.join("Game/SpecialPopup.lua"), view_src).unwrap();
    fs::write(lua_root.join("Game/UpdaterService.lua"), updater_src).unwrap();

    let out_dir = lua_root.join(".emmy").join("generated");
    let sync = sync_workspace_metadata(&lua_root, &out_dir, &OopSynthConfig::default(), false, true)
        .unwrap();

    // 1. `preferredAutoRequireFunction` detected `import` (6 calls vs 0 `require`)!
    assert_eq!(sync.detection.preferred_auto_require_function, "import");
    let emmyrc_text = fs::read_to_string(lua_root.join(".emmyrc.json")).unwrap();
    assert!(emmyrc_text.contains("\"autoRequireFunction\": \"import\""));

    // 2. `source_index.json` has `classPrefabs` gutter links for BOTH `BasePopup` and `SpecialPopup`!
    let idx: SourceIndex =
        serde_json::from_str(&fs::read_to_string(out_dir.join("source_index.json")).unwrap())
            .unwrap();
    let sp_links = idx
        .class_prefabs
        .get("SpecialPopup")
        .expect("SpecialPopup prefab gutter link");
    assert!(sp_links.iter().any(|l| l.prefab_name == "SpecialPopupVariant" && l.outlet_count >= 2));

    // 3. Real `VirtualWorkspace` verifies:
    //    - Prefab Variant inherited `CloseBtn` (Button) + added `SpecialSlider` (Slider)!
    //    - `local function _GetStartupSessionId(self)` inferred `self: UpdaterService`, so
    //      `HELPER_RETRY` is `integer` and `HELPER_SID` is `integer`!
    let unity_stub = fs::read_to_string(out_dir.join("unity_xlua_scan.d.lua")).unwrap();
    let oop_stub = fs::read_to_string(out_dir.join("oop_meta.d.lua")).unwrap();
    let prefab_stub = fs::read_to_string(out_dir.join("prefab_ui_meta.d.lua")).unwrap();

    let mut ws = VirtualWorkspace::new_with_init_std_lib();
    ws.def_files(vec![
        ("unity_xlua_scan.d.lua", &unity_stub),
        ("oop_meta.d.lua", &oop_stub),
        ("prefab_ui_meta.d.lua", &prefab_stub),
        ("SpecialPopup.lua", view_src),
        ("UpdaterService.lua", updater_src),
    ]);

    for (expr, expected) in [
        ("VAR_BTN", "boolean"),
        ("VAR_SLIDER", "number"),
        ("HELPER_RETRY", "3"),
        ("HELPER_VIEW", "SpecialPopup"),
        ("HELPER_DIRECT", "integer"),
        ("HELPER_SID", "integer"),
    ] {
        let ty = ws.expr_ty(expr);
        assert_eq!(ws.humanize_type(ty), expected, "unexpected type for {}", expr);
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn indexes_lua_inheritance_graph_cs_lua_callbacks_and_rich_prefab_outlets() {
    let root = make_temp_dir("ide_gutter_graph");
    fs::create_dir_all(root.join("ProjectSettings")).unwrap();
    fs::create_dir_all(root.join("Assets/Scripts/UI")).unwrap();
    fs::create_dir_all(root.join("Assets/Prefabs")).unwrap();
    fs::create_dir_all(root.join("Product/Lua/Game")).unwrap();

    fs::write(
        root.join("ProjectSettings/ProjectVersion.txt"),
        "m_EditorVersion: 2022.3.50f1\n",
    )
    .unwrap();
    fs::write(
        root.join("Assets/Scripts/UI/UILuaDialog.cs"),
        r#"using XLua;
namespace Engine.UI
{
    public class UILuaDialog
    {
        public void Setup(LuaTable mluaTable)
        {
            var luaAwake = mluaTable.Get<LuaFunction>("Awake");
            var luaInit = mluaTable.Get<LuaFunction>("OnInitialize");
            var luaFin = mluaTable.Get<LuaFunction>("OnFinalize");
            var luaSec = mluaTable.Get<System.Action<int>>("RunEverySecond");
            var ctor = mluaTable.Get<LuaFunction>("New");
        }
    }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("Assets/Scripts/UI/UILuaDialog.cs.meta"),
        "fileFormatVersion: 2\nguid: 11112222333344445555666677778888\n",
    )
    .unwrap();
    fs::write(
        root.join("Assets/Prefabs/ShopDialog.prefab"),
        r#"%YAML 1.1
%TAG !u! tag:unity3d.com,2011:
--- !u!1 &100
GameObject:
  m_Name: ShopDialog
--- !u!114 &101
MonoBehaviour:
  m_GameObject: {fileID: 100}
  m_Script: {fileID: 11500000, guid: 11112222333344445555666677778888, type: 3}
  UILuaPath: Game.ShopDialog
--- !u!114 &102
MonoBehaviour:
  m_GameObject: {fileID: 100}
  outletInfos:
  - Name: BuyBtn
    ComponentType: UnityEngine.UI.Button
  - Name: PriceTxt
    ComponentType: CustomText
"#,
    )
    .unwrap();

    let lua_root = root.join("Product/Lua");
    fs::write(
        lua_root.join("Game/BaseDialog.lua"),
        r#"---@class BaseDialog
local BaseDialog = Class("BaseDialog")

function BaseDialog:OnShow()
end

function BaseDialog:Refresh()
end

return BaseDialog
"#,
    )
    .unwrap();
    fs::write(
        lua_root.join("Game/ShopDialog.lua"),
        r#"local BaseDialog = import("Game.BaseDialog")

---@class ShopDialog : BaseDialog
local ShopDialog = Class("ShopDialog", BaseDialog)

function ShopDialog:OnInitialize()
end

function ShopDialog:OnShow()
end

function ShopDialog:OnFinalize()
end

function ShopDialog:RunEverySecond()
end

return ShopDialog
"#,
    )
    .unwrap();

    let out_dir = lua_root.join(".emmy").join("generated");
    sync_workspace_metadata(&lua_root, &out_dir, &OopSynthConfig::default(), false, false).unwrap();

    let idx: SourceIndex =
        serde_json::from_str(&fs::read_to_string(out_dir.join("source_index.json")).unwrap())
            .unwrap();

    // 1. Class inheritance graph indexed both directions
    let supers = idx.class_supers.get("ShopDialog").expect("ShopDialog supers");
    assert!(supers.iter().any(|s| s == "BaseDialog"));
    let subs = idx
        .class_subclasses
        .get("BaseDialog")
        .expect("BaseDialog subclasses");
    assert!(subs.iter().any(|s| s == "ShopDialog"));

    // 2. C# -> Lua callbacks indexed (and generic `New` excluded!)
    for cb in ["Awake", "OnInitialize", "OnFinalize", "RunEverySecond"] {
        let sites = idx
            .cs_lua_callbacks
            .get(cb)
            .unwrap_or_else(|| panic!("expected C# callback for {}", cb));
        assert!(
            sites.iter().any(|s| s.file.ends_with("UILuaDialog.cs") && s.cs_class.as_deref() == Some("UILuaDialog")),
            "unexpected callback sites for {}: {:?}",
            cb,
            sites
        );
    }
    assert!(
        !idx.cs_lua_callbacks.contains_key("New"),
        "generic `New` must not pollute C# callback gutter icons"
    );

    // 3. Rich Prefab outlets preview populated
    let links = idx.class_prefabs.get("ShopDialog").expect("ShopDialog prefab link");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].outlet_count, 2);
    assert!(
        links[0]
            .outlets
            .iter()
            .any(|o| o.name == "BuyBtn" && o.component_type == "UnityEngine.UI.Button"),
        "expected BuyBtn outlet preview: {:?}",
        links[0].outlets
    );
    assert!(
        links[0]
            .outlets
            .iter()
            .any(|o| o.name == "PriceTxt" && o.component_type == "CustomText"),
        "expected PriceTxt outlet preview: {:?}",
        links[0].outlets
    );

    let _ = fs::remove_dir_all(&root);
}

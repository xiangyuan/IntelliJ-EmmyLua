use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::oop_synth::write_if_changed;
use crate::project_detect::{is_ignored_dir, relative_posix_path};
use crate::source_index::{PrefabClassLink, PrefabOutletPreview, SourceIndex, SourceLocation};
use crate::unity_scan::is_valid_ident;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefabScanReport {
    pub scanned_prefabs: usize,
    pub extracted_nodes: usize,
    #[serde(default)]
    pub bound_lua_classes: usize,
    #[serde(default)]
    pub bound_outlet_fields: usize,
    #[serde(default)]
    pub referenced_cs_types: BTreeSet<String>,
    pub output_file: Option<String>,
    pub changed: bool,
}

#[derive(Debug, Clone)]
struct PrefabNode {
    path: String,
    primary_component: String,
    #[allow(dead_code)]
    components: Vec<String>,
    line: usize,
}

#[derive(Debug, Clone)]
struct OutletFieldBinding {
    name: String,
    raw_component_type: String,
    lua_type: String,
    rel_file: String,
    line: usize,
}

#[derive(Debug, Clone)]
struct LuaClassPrefabBinding {
    class_name: String,
    controller_type: Option<String>,
    source_prefabs: BTreeSet<String>,
    binding_loc: SourceLocation,
    fields: BTreeMap<String, OutletFieldBinding>,
}

#[derive(Debug, Clone)]
struct PrefabUiInfo {
    prefab_name: String,
    rel_file: String,
    nodes: Vec<PrefabNode>,
}

/// Pure-Rust offline Unity `.prefab` / `.unity` YAML parser.
/// Reconstructs:
/// 1. `GameObject` / `Transform` / `RectTransform` hierarchy for typed `FindUI` overloads;
/// 2. `LuaOutlet` (`outletInfos`) + `UILuaPath` / `LuaPath` bindings directly onto the
///    bound Lua UI classes (`---@class GameStartInit` + `---@field ...`) so UI Lua scripts
///    get full field completion, type checking, and Go-To-Definition to `.prefab` lines with
///    ZERO manual `---@field` annotations!
pub fn scan_unity_prefabs(
    workspace_root: &Path,
    unity_root: &Path,
    out_dir: &Path,
    source_index: &mut SourceIndex,
) -> Result<PrefabScanReport, std::io::Error> {
    scan_unity_prefabs_with_classes(
        workspace_root,
        unity_root,
        out_dir,
        &BTreeSet::new(),
        &BTreeMap::new(),
        source_index,
    )
}

pub fn scan_unity_prefabs_with_classes(
    workspace_root: &Path,
    unity_root: &Path,
    out_dir: &Path,
    known_lua_classes: &BTreeSet<String>,
    explicit_lua_class_fields: &BTreeMap<String, BTreeSet<String>>,
    source_index: &mut SourceIndex,
) -> Result<PrefabScanReport, std::io::Error> {
    let assets_dir = unity_root.join("Assets");
    if !assets_dir.is_dir() {
        return Ok(PrefabScanReport {
            scanned_prefabs: 0,
            extracted_nodes: 0,
            bound_lua_classes: 0,
            bound_outlet_fields: 0,
            referenced_cs_types: BTreeSet::new(),
            output_file: None,
            changed: false,
        });
    }

    // Single-pass walk over `Assets/` collecting `.cs.meta` script GUIDs, `.prefab.meta` GUIDs,
    // `.prefab`, and `.unity` paths
    let mut guid_to_script: BTreeMap<String, String> = BTreeMap::new();
    let mut guid_to_cs_path: BTreeMap<String, std::path::PathBuf> = BTreeMap::new();
    let mut guid_to_prefab_rel: BTreeMap<String, String> = BTreeMap::new();
    let mut prefab_paths: Vec<(std::path::PathBuf, bool)> = Vec::new(); // (path, is_scene)

    for entry in WalkDir::new(&assets_dir)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if fname.ends_with(".cs.meta") {
            let class_name = fname.trim_end_matches(".cs.meta");
            if is_valid_ident(class_name)
                && let Ok(meta_text) = fs::read_to_string(path)
                && let Some(guid) = meta_text
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("guid:"))
                    .map(|g| g.trim().to_string())
            {
                let cs_path = path.with_extension("");
                guid_to_script.insert(guid.clone(), format!("CS.{}", class_name));
                if cs_path.is_file() {
                    guid_to_cs_path.insert(guid, cs_path);
                }
            }
        } else if fname.ends_with(".prefab.meta") {
            if let Ok(meta_text) = fs::read_to_string(path)
                && let Some(guid) = meta_text
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("guid:"))
                    .map(|g| g.trim().to_string())
            {
                let prefab_path = path.with_extension("");
                if prefab_path.is_file() {
                    guid_to_prefab_rel.insert(guid, relative_posix_path(workspace_root, &prefab_path));
                }
            }
        } else if fname.ends_with(".prefab") {
            prefab_paths.push((path.to_path_buf(), false));
        } else if fname.ends_with(".unity") {
            prefab_paths.push((path.to_path_buf(), true));
        }
    }

    // Lazy cache of script GUID -> full C# type name (`CS.Engine.UI.UILuaDialog`)
    let mut resolved_guid_full_types: BTreeMap<String, String> = BTreeMap::new();
    let mut prefabs: Vec<PrefabUiInfo> = Vec::new();
    let mut lua_class_bindings: BTreeMap<String, LuaClassPrefabBinding> = BTreeMap::new();
    let mut base_bindings_by_rel: BTreeMap<String, Vec<LuaClassPrefabBinding>> = BTreeMap::new();
    let mut variant_overrides: Vec<RawPrefabVariantOverride> = Vec::new();
    let mut referenced_cs_types: BTreeSet<String> = BTreeSet::new();
    let mut total_nodes = 0usize;

    for (path, is_scene) in &prefab_paths {
        // Check size before reading (allow up to 10MB for large UI prefabs / scenes)
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        if meta.len() > 10 * 1024 * 1024 {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        if !content.starts_with("%YAML") {
            continue;
        }
        let has_outlet_or_lua_path = content.contains("outletInfos:")
            || content.contains("UILuaPath:")
            || content.contains("LuaPath:")
            || content.contains("luaPath:")
            || content.contains("LuaScript:");
        let has_variant_override = content.contains("--- !u!1001")
            && (content.contains("outletInfos.Array.data[")
                || content.contains("propertyPath: UILuaPath")
                || content.contains("propertyPath: LuaPath"));
        let is_ui_prefab = !*is_scene
            && (content.contains("!u!224 ")
                || content.contains("m_OnClick:")
                || content.contains("m_FontData:")
                || content.contains("m_fontAsset:"));

        if !has_outlet_or_lua_path && !has_variant_override && !is_ui_prefab {
            continue;
        }

        let rel = relative_posix_path(workspace_root, path);
        let prefab_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Prefab")
            .to_string();

        // 1. Extract LuaOutlet (`outletInfos`) + `UILuaPath`/`LuaPath` -> Lua class bindings!
        if has_outlet_or_lua_path {
            let parsed_bindings = parse_prefab_lua_outlets(
                &content,
                &rel,
                &prefab_name,
                known_lua_classes,
                &guid_to_script,
                &guid_to_cs_path,
                &mut resolved_guid_full_types,
            );
            if !parsed_bindings.is_empty() {
                base_bindings_by_rel.insert(rel.clone(), parsed_bindings.clone());
            }
            for binding in parsed_bindings {
                record_class_prefab_link(source_index, &binding, &rel, &prefab_name);
                if let Some(ref ctrl) = binding.controller_type {
                    let clean = ctrl.strip_prefix("CS.").unwrap_or(ctrl);
                    if !clean.is_empty() {
                        referenced_cs_types.insert(clean.to_string());
                    }
                }
                for field in binding.fields.values() {
                    if !field.raw_component_type.is_empty() {
                        referenced_cs_types.insert(field.raw_component_type.clone());
                    }
                }
                merge_lua_class_binding(&mut lua_class_bindings, binding);
            }
        }

        // 1b. Collect Nested Prefab / Prefab Variant `!u!1001` `m_Modifications` overrides
        if has_variant_override {
            variant_overrides.extend(parse_prefab_variant_overrides(&content, &rel, &prefab_name));
        }

        // 2. Extract Transform/RectTransform node paths for UI prefabs (`<= 2MB` for speed)
        if is_ui_prefab && content.len() <= 2 * 1024 * 1024 {
            let nodes = parse_prefab_yaml(&content, &guid_to_script);
            if !nodes.is_empty() {
                for node in &nodes {
                    let loc = SourceLocation::new(&rel, node.line, "prefab_node");
                    source_index.register_string_target(format!("UI:{}", node.path), loc.clone());
                    source_index.register_symbol(
                        format!("PrefabUI.{}:{}", prefab_name, node.path),
                        loc,
                    );
                }
                total_nodes += nodes.len();
                prefabs.push(PrefabUiInfo {
                    prefab_name,
                    rel_file: rel,
                    nodes,
                });
            }
        }
    }

    // Pass 2: Apply Nested Prefab / Prefab Variant `!u!1001` `m_Modifications` overrides
    for var_ov in variant_overrides {
        let base_bindings = var_ov
            .source_prefab_guid
            .as_deref()
            .and_then(|g| guid_to_prefab_rel.get(g))
            .and_then(|rel| base_bindings_by_rel.get(rel));

        let mut derived = if let Some(override_lua_path) = var_ov.lua_path_override.as_deref()
            && let Some(cls_name) = resolve_lua_class_from_path(override_lua_path)
        {
            let mut b = base_bindings
                .and_then(|list| list.first())
                .cloned()
                .unwrap_or_else(|| LuaClassPrefabBinding {
                    class_name: cls_name.clone(),
                    controller_type: None,
                    source_prefabs: BTreeSet::new(),
                    binding_loc: SourceLocation::new(&var_ov.rel_file, var_ov.line, "prefab_outlet"),
                    fields: BTreeMap::new(),
                });
            b.class_name = cls_name;
            b.binding_loc = SourceLocation::new(&var_ov.rel_file, var_ov.line, "prefab_outlet");
            b.source_prefabs.insert(var_ov.prefab_name.clone());
            vec![b]
        } else if let Some(list) = base_bindings {
            list.clone()
        } else {
            Vec::new()
        };

        for b in &mut derived {
            for (fname, raw_comp, fline) in &var_ov.outlet_overrides {
                let (norm_raw, lua_ty) = normalize_outlet_component_type(raw_comp);
                if !norm_raw.is_empty() {
                    referenced_cs_types.insert(norm_raw.clone());
                }
                b.fields.insert(
                    fname.clone(),
                    OutletFieldBinding {
                        name: fname.clone(),
                        raw_component_type: norm_raw,
                        lua_type: lua_ty,
                        rel_file: var_ov.rel_file.clone(),
                        line: *fline,
                    },
                );
            }
            record_class_prefab_link(source_index, b, &var_ov.rel_file, &var_ov.prefab_name);
            merge_lua_class_binding(&mut lua_class_bindings, b.clone());
        }
    }

    // Register LuaOutlet fields in `source_index` so `Cmd+Click` on `self.UpdateBottom` jumps to `.prefab`!
    let mut total_outlet_fields = 0usize;
    for (cls_name, binding) in &lua_class_bindings {
        let mut member_names = Vec::with_capacity(binding.fields.len());
        for (fname, f) in &binding.fields {
            let loc = SourceLocation::new(&f.rel_file, f.line, "prefab_outlet")
                .with_owner(cls_name);
            source_index.register_symbol(format!("{}.{}", cls_name, fname), loc);
            member_names.push(fname.clone());
            total_outlet_fields += 1;
        }
        if !member_names.is_empty() {
            source_index.register_class_members(cls_name, member_names);
        }
    }

    let rendered =
        render_prefab_meta_lua(&prefabs, &lua_class_bindings, explicit_lua_class_fields);
    fs::create_dir_all(out_dir)?;
    let out_file = out_dir.join("prefab_ui_meta.d.lua");
    let changed = write_if_changed(&out_file, &rendered)?;

    Ok(PrefabScanReport {
        scanned_prefabs: prefabs.len(),
        extracted_nodes: total_nodes,
        bound_lua_classes: lua_class_bindings.len(),
        bound_outlet_fields: total_outlet_fields,
        referenced_cs_types,
        output_file: Some(out_file.to_string_lossy().to_string()),
        changed,
    })
}

#[allow(dead_code)]
fn build_cs_guid_map(assets_dir: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for entry in WalkDir::new(assets_dir)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.ends_with(".cs.meta") {
            continue;
        }
        let Ok(meta_text) = fs::read_to_string(path) else {
            continue;
        };
        if let Some(guid) = meta_text
            .lines()
            .find_map(|l| l.trim().strip_prefix("guid:"))
            .map(|g| g.trim().to_string())
        {
            let class_name = fname.trim_end_matches(".cs.meta");
            if is_valid_ident(class_name) {
                map.insert(guid, format!("CS.{}", class_name));
            }
        }
    }
    map
}

#[derive(Default)]
struct YamlGo {
    name: String,
    line: usize,
    component_ids: Vec<String>,
}

#[derive(Default)]
struct YamlTransform {
    go_id: String,
    father_id: Option<String>,
    is_rect: bool,
}

fn parse_prefab_yaml(content: &str, guid_to_script: &BTreeMap<String, String>) -> Vec<PrefabNode> {
    let mut game_objects: BTreeMap<String, YamlGo> = BTreeMap::new();
    let mut transforms: BTreeMap<String, YamlTransform> = BTreeMap::new();
    let mut comp_types: BTreeMap<String, String> = BTreeMap::new(); // comp_file_id -> CS.* type

    let mut cur_class_id: u32 = 0;
    let mut cur_file_id = String::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();

        if let Some(header) = trimmed.strip_prefix("--- !u!") {
            // Format: `--- !u!1 &123456789`
            let mut parts = header.split_whitespace();
            cur_class_id = parts
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            cur_file_id = parts
                .next()
                .map(|s| s.trim_start_matches('&').to_string())
                .unwrap_or_default();

            match cur_class_id {
                1 => {
                    game_objects.entry(cur_file_id.clone()).or_insert_with(|| YamlGo {
                        name: String::new(),
                        line: line_no,
                        component_ids: Vec::new(),
                    });
                }
                4 | 224 => {
                    transforms
                        .entry(cur_file_id.clone())
                        .or_insert_with(|| YamlTransform {
                            go_id: String::new(),
                            father_id: None,
                            is_rect: cur_class_id == 224,
                        });
                    comp_types.insert(
                        cur_file_id.clone(),
                        if cur_class_id == 224 {
                            "CS.UnityEngine.RectTransform".to_string()
                        } else {
                            "CS.UnityEngine.Transform".to_string()
                        },
                    );
                }
                cid => {
                    if let Some(known) = unity_builtin_class_id(cid) {
                        comp_types.insert(cur_file_id.clone(), known.to_string());
                    }
                }
            }
            continue;
        }

        if cur_file_id.is_empty() {
            continue;
        }

        match cur_class_id {
            // GameObject
            1 => {
                if let Some(name) = trimmed.strip_prefix("m_Name:") {
                    if let Some(go) = game_objects.get_mut(&cur_file_id) {
                        go.name = name.trim().trim_matches('"').to_string();
                    }
                } else if trimmed.starts_with("- component:")
                    && let Some(cid) = extract_file_id(trimmed)
                    && let Some(go) = game_objects.get_mut(&cur_file_id)
                {
                    go.component_ids.push(cid);
                }
            }
            // Transform / RectTransform
            4 | 224 => {
                if trimmed.starts_with("m_GameObject:")
                    && let Some(gid) = extract_file_id(trimmed)
                    && let Some(tf) = transforms.get_mut(&cur_file_id)
                {
                    tf.go_id = gid;
                } else if trimmed.starts_with("m_Father:")
                    && let Some(fid) = extract_file_id(trimmed)
                    && fid != "0"
                    && let Some(tf) = transforms.get_mut(&cur_file_id)
                {
                    tf.father_id = Some(fid);
                }
            }
            // MonoBehaviour (classID 114): detect Button/Text/Image/TMP_Text or custom script by GUID/fields
            114 => {
                if trimmed.starts_with("m_Script:") {
                    if let Some(guid) = extract_guid(trimmed) {
                        if let Some(mapped) = map_known_ui_guid(&guid)
                            .map(str::to_string)
                            .or_else(|| guid_to_script.get(&guid).cloned())
                        {
                            comp_types.insert(cur_file_id.clone(), mapped);
                        } else {
                            comp_types
                                .entry(cur_file_id.clone())
                                .or_insert_with(|| "CS.UnityEngine.MonoBehaviour".to_string());
                        }
                    }
                } else if trimmed.starts_with("m_OnClick:") {
                    comp_types.insert(cur_file_id.clone(), "CS.UnityEngine.UI.Button".to_string());
                } else if trimmed.starts_with("m_Sprite:") {
                    comp_types.insert(cur_file_id.clone(), "CS.UnityEngine.UI.Image".to_string());
                } else if trimmed.starts_with("m_FontData:") {
                    comp_types.insert(cur_file_id.clone(), "CS.UnityEngine.UI.Text".to_string());
                } else if trimmed.starts_with("m_fontAsset:") {
                    comp_types.insert(cur_file_id.clone(), "CS.TMPro.TMP_Text".to_string());
                }
            }
            _ => {}
        }
    }

    // Reconstruct full Transform paths from root -> child
    let mut nodes = Vec::new();
    for (tf_id, tf) in &transforms {
        let Some(go) = game_objects.get(&tf.go_id) else {
            continue;
        };
        if go.name.is_empty() {
            continue;
        }
        let path = build_transform_path(tf_id, &transforms, &game_objects);
        let mut components = Vec::new();
        let mut seen = BTreeSet::new();
        for cid in &go.component_ids {
            if let Some(cty) = comp_types.get(cid)
                && seen.insert(cty.clone())
            {
                components.push(cty.clone());
            }
        }
        let primary_component = pick_primary_ui_component(&components, tf.is_rect);
        nodes.push(PrefabNode {
            path,
            primary_component,
            components,
            line: go.line,
        });
    }

    nodes.sort_by(|a, b| a.path.cmp(&b.path));
    nodes
}

fn build_transform_path(
    tf_id: &str,
    transforms: &BTreeMap<String, YamlTransform>,
    game_objects: &BTreeMap<String, YamlGo>,
) -> String {
    let mut parts = Vec::new();
    let mut cur = Some(tf_id);
    let mut depth = 0;
    while let Some(id) = cur
        && depth < 32
    {
        if let Some(tf) = transforms.get(id) {
            if let Some(go) = game_objects.get(&tf.go_id)
                && !go.name.is_empty()
            {
                parts.push(go.name.as_str());
            }
            cur = tf.father_id.as_deref();
        } else {
            break;
        }
        depth += 1;
    }
    parts.reverse();
    parts.join("/")
}

fn pick_primary_ui_component(components: &[String], is_rect: bool) -> String {
    for preferred in [
        "CS.UnityEngine.UI.Button",
        "CS.TMPro.TMP_Text",
        "CS.UnityEngine.UI.Text",
        "CS.UnityEngine.UI.Image",
        "CS.UnityEngine.UI.Toggle",
        "CS.UnityEngine.UI.Slider",
        "CS.UnityEngine.UI.ScrollRect",
        "CS.UnityEngine.Animator",
        "CS.UnityEngine.AudioSource",
    ] {
        if components.iter().any(|c| c == preferred) {
            return preferred.to_string();
        }
    }
    for c in components {
        if c != "CS.UnityEngine.Transform"
            && c != "CS.UnityEngine.RectTransform"
            && c != "CS.UnityEngine.CanvasRenderer"
        {
            return c.clone();
        }
    }
    if is_rect {
        "CS.UnityEngine.RectTransform".to_string()
    } else {
        "CS.UnityEngine.Transform".to_string()
    }
}

fn unity_builtin_class_id(cid: u32) -> Option<&'static str> {
    match cid {
        20 => Some("CS.UnityEngine.Camera"),
        82 => Some("CS.UnityEngine.AudioSource"),
        95 => Some("CS.UnityEngine.Animator"),
        198 => Some("CS.UnityEngine.ParticleSystem"),
        222 => Some("CS.UnityEngine.CanvasRenderer"),
        223 => Some("CS.UnityEngine.Canvas"),
        _ => None,
    }
}

fn map_known_ui_guid(_guid: &str) -> Option<&'static str> {
    None
}

fn extract_file_id(line: &str) -> Option<String> {
    let pos = line.find("fileID:")? + "fileID:".len();
    let rest = line[pos..].trim();
    let id = rest
        .split([',', '}', ' '])
        .next()?
        .trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

fn extract_guid(line: &str) -> Option<String> {
    let pos = line.find("guid:")? + "guid:".len();
    let rest = line[pos..].trim();
    let guid = rest
        .split([',', '}', ' '])
        .next()?
        .trim();
    if guid.is_empty() {
        None
    } else {
        Some(guid.to_string())
    }
}

#[derive(Default)]
struct RawMonoLuaScript {
    go_id: String,
    lua_path: String,
    script_guid: Option<String>,
    line: usize,
}

#[derive(Default)]
struct RawMonoOutlet {
    go_id: String,
    entries: Vec<(String, String, usize)>, // (Name, ComponentType, line)
}

fn parse_prefab_lua_outlets(
    content: &str,
    rel_file: &str,
    prefab_name: &str,
    known_lua_classes: &BTreeSet<String>,
    guid_to_script: &BTreeMap<String, String>,
    guid_to_cs_path: &BTreeMap<String, std::path::PathBuf>,
    resolved_guid_cache: &mut BTreeMap<String, String>,
) -> Vec<LuaClassPrefabBinding> {
    let mut lua_scripts: Vec<RawMonoLuaScript> = Vec::new();
    let mut outlets: Vec<RawMonoOutlet> = Vec::new();

    // State per `--- !u!114` MonoBehaviour block
    let mut in_mono = false;
    let mut cur_go_id = String::new();
    let mut cur_script_guid: Option<String> = None;
    let mut cur_lua_path: Option<(String, usize)> = None;
    let mut in_outlet_list = false;
    let mut cur_outlets: Vec<(String, String, usize)> = Vec::new();
    let mut pending_outlet_name: Option<(String, usize)> = None;
    let mut pending_outlet_type: Option<String> = None;

    let flush_pending_outlet =
        |cur_outlets: &mut Vec<(String, String, usize)>,
         pending_name: &mut Option<(String, usize)>,
         pending_type: &mut Option<String>| {
            if let Some((name, line)) = pending_name.take() {
                let comp = pending_type.take().unwrap_or_default();
                if is_valid_ident(&name) {
                    cur_outlets.push((name, comp, line));
                }
            } else {
                *pending_type = None;
            }
        };

    let flush_mono =
        |lua_scripts: &mut Vec<RawMonoLuaScript>,
         outlets: &mut Vec<RawMonoOutlet>,
         cur_go_id: &mut String,
         cur_script_guid: &mut Option<String>,
         cur_lua_path: &mut Option<(String, usize)>,
         cur_outlets: &mut Vec<(String, String, usize)>| {
            if let Some((lpath, lline)) = cur_lua_path.take()
                && !cur_go_id.is_empty()
            {
                lua_scripts.push(RawMonoLuaScript {
                    go_id: cur_go_id.clone(),
                    lua_path: lpath,
                    script_guid: cur_script_guid.clone(),
                    line: lline,
                });
            }
            if !cur_outlets.is_empty() {
                outlets.push(RawMonoOutlet {
                    go_id: cur_go_id.clone(),
                    entries: std::mem::take(cur_outlets),
                });
            }
            cur_go_id.clear();
            *cur_script_guid = None;
        };

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();

        if let Some(header) = trimmed.strip_prefix("--- !u!") {
            if in_mono {
                flush_pending_outlet(
                    &mut cur_outlets,
                    &mut pending_outlet_name,
                    &mut pending_outlet_type,
                );
                flush_mono(
                    &mut lua_scripts,
                    &mut outlets,
                    &mut cur_go_id,
                    &mut cur_script_guid,
                    &mut cur_lua_path,
                    &mut cur_outlets,
                );
            }
            let cid = header
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            in_mono = cid == 114;
            in_outlet_list = false;
            continue;
        }

        if !in_mono {
            continue;
        }

        if trimmed.starts_with("m_GameObject:") {
            if let Some(gid) = extract_file_id(trimmed) {
                cur_go_id = gid;
            }
            continue;
        }

        if trimmed.starts_with("m_Script:") {
            cur_script_guid = extract_guid(trimmed);
            continue;
        }

        if trimmed.starts_with("outletInfos:") {
            in_outlet_list = !trimmed.ends_with("[]");
            continue;
        }

        if in_outlet_list {
            // Item starts with `- Name: Foo` (2 spaces + `- Name:`)
            if let Some(rest) = trimmed.strip_prefix("- Name:") {
                flush_pending_outlet(
                    &mut cur_outlets,
                    &mut pending_outlet_name,
                    &mut pending_outlet_type,
                );
                let name = rest.trim().trim_matches('"').trim_matches('\'').to_string();
                if !name.is_empty() {
                    pending_outlet_name = Some((name, line_no));
                }
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("ComponentType:") {
                let comp = rest.trim().trim_matches('"').trim_matches('\'').to_string();
                pending_outlet_type = Some(comp);
                continue;
            }
            if trimmed.starts_with("TargetObject:") || trimmed.starts_with("Object:") {
                continue;
            }
            // Any other top-level MonoBehaviour key (2-space indented, not `- `) ends `outletInfos:`
            if raw_line.starts_with("  ")
                && !raw_line.starts_with("   ")
                && !trimmed.starts_with('-')
            {
                flush_pending_outlet(
                    &mut cur_outlets,
                    &mut pending_outlet_name,
                    &mut pending_outlet_type,
                );
                in_outlet_list = false;
            }
        }

        if let Some(lpath) = extract_lua_script_path_field(trimmed) {
            cur_lua_path = Some((lpath, line_no));
        }
    }

    if in_mono {
        flush_pending_outlet(
            &mut cur_outlets,
            &mut pending_outlet_name,
            &mut pending_outlet_type,
        );
        flush_mono(
            &mut lua_scripts,
            &mut outlets,
            &mut cur_go_id,
            &mut cur_script_guid,
            &mut cur_lua_path,
            &mut cur_outlets,
        );
    }

    if lua_scripts.is_empty() && outlets.is_empty() {
        return Vec::new();
    }

    // Index outlets by GameObject fileID
    let mut outlets_by_go: BTreeMap<String, Vec<(String, String, usize)>> = BTreeMap::new();
    for o in &outlets {
        outlets_by_go
            .entry(o.go_id.clone())
            .or_default()
            .extend(o.entries.iter().cloned());
    }

    let mut result = Vec::new();
    let mut matched_outlet_gos: BTreeSet<String> = BTreeSet::new();

    for script in &lua_scripts {
        let Some(cls_name) = resolve_lua_class_from_path(&script.lua_path) else {
            continue;
        };
        let controller_type = script.script_guid.as_deref().and_then(|g| {
            resolve_full_cs_type_for_guid(g, guid_to_script, guid_to_cs_path, resolved_guid_cache)
        });

        let mut field_entries = outlets_by_go.get(&script.go_id).cloned().unwrap_or_default();
        if !field_entries.is_empty() {
            matched_outlet_gos.insert(script.go_id.clone());
        } else if lua_scripts.len() == 1 && outlets.len() == 1 {
            // Single Lua binding + single LuaOutlet in prefab -> pair even if on child GO
            field_entries = outlets[0].entries.clone();
            matched_outlet_gos.insert(outlets[0].go_id.clone());
        }

        let mut fields = BTreeMap::new();
        for (fname, raw_comp, fline) in field_entries {
            let (norm_raw, lua_ty) = normalize_outlet_component_type(&raw_comp);
            fields.entry(fname.clone()).or_insert(OutletFieldBinding {
                name: fname,
                raw_component_type: norm_raw,
                lua_type: lua_ty,
                rel_file: rel_file.to_string(),
                line: fline,
            });
        }

        let mut source_prefabs = BTreeSet::new();
        source_prefabs.insert(prefab_name.to_string());
        result.push(LuaClassPrefabBinding {
            class_name: cls_name,
            controller_type,
            source_prefabs,
            binding_loc: SourceLocation::new(rel_file, script.line, "prefab_outlet"),
            fields,
        });
    }

    // Fallback: prefab with 1 LuaOutlet and NO explicit `LuaPath`, whose prefab stem matches a known Lua class
    if lua_scripts.is_empty()
        && outlets.len() == 1
        && known_lua_classes.contains(prefab_name)
    {
        let mut fields = BTreeMap::new();
        let first_line = outlets[0].entries.first().map(|e| e.2).unwrap_or(1);
        for (fname, raw_comp, fline) in &outlets[0].entries {
            let (norm_raw, lua_ty) = normalize_outlet_component_type(raw_comp);
            fields.entry(fname.clone()).or_insert(OutletFieldBinding {
                name: fname.clone(),
                raw_component_type: norm_raw,
                lua_type: lua_ty,
                rel_file: rel_file.to_string(),
                line: *fline,
            });
        }
        let mut source_prefabs = BTreeSet::new();
        source_prefabs.insert(prefab_name.to_string());
        result.push(LuaClassPrefabBinding {
            class_name: prefab_name.to_string(),
            controller_type: None,
            source_prefabs,
            binding_loc: SourceLocation::new(rel_file, first_line, "prefab_outlet"),
            fields,
        });
    }

    result
}

fn extract_lua_script_path_field(trimmed_line: &str) -> Option<String> {
    for prefix in [
        "UILuaPath:",
        "LuaPath:",
        "luaPath:",
        "LuaScript:",
        "luaScript:",
        "ScriptPath:",
        "LuaClass:",
    ] {
        if let Some(rest) = trimmed_line.strip_prefix(prefix) {
            let val = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn resolve_lua_class_from_path(raw: &str) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_end_matches(".lua.txt")
        .trim_end_matches(".lua")
        .replace(['/', '\\'], ".");
    let last = cleaned.rsplit('.').next()?.trim();
    if is_valid_ident(last) {
        Some(last.to_string())
    } else {
        None
    }
}

fn normalize_outlet_component_type(raw: &str) -> (String, String) {
    let cleaned = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if cleaned.is_empty() {
        return (String::new(), "CS.UnityEngine.GameObject".to_string());
    }
    let without_cs = cleaned.strip_prefix("CS.").unwrap_or(cleaned);
    let full = match without_cs {
        "GameObject" => "UnityEngine.GameObject",
        "Transform" => "UnityEngine.Transform",
        "RectTransform" => "UnityEngine.RectTransform",
        "Component" => "UnityEngine.Component",
        "Canvas" => "UnityEngine.Canvas",
        "CanvasGroup" => "UnityEngine.CanvasGroup",
        "Camera" => "UnityEngine.Camera",
        "Animator" => "UnityEngine.Animator",
        "AudioSource" => "UnityEngine.AudioSource",
        "SpriteRenderer" => "UnityEngine.SpriteRenderer",
        "ParticleSystem" => "UnityEngine.ParticleSystem",
        "Button" => "UnityEngine.UI.Button",
        "Text" => "UnityEngine.UI.Text",
        "Image" => "UnityEngine.UI.Image",
        "RawImage" => "UnityEngine.UI.RawImage",
        "Slider" => "UnityEngine.UI.Slider",
        "Toggle" => "UnityEngine.UI.Toggle",
        "ScrollRect" => "UnityEngine.UI.ScrollRect",
        "InputField" => "UnityEngine.UI.InputField",
        "TMP_Text" => "TMPro.TMP_Text",
        "TextMeshProUGUI" => "TMPro.TextMeshProUGUI",
        "TextMeshPro" => "TMPro.TextMeshPro",
        other => other,
    };
    (full.to_string(), format!("CS.{}", full))
}

fn resolve_full_cs_type_for_guid(
    guid: &str,
    guid_to_script: &BTreeMap<String, String>,
    guid_to_cs_path: &BTreeMap<String, std::path::PathBuf>,
    cache: &mut BTreeMap<String, String>,
) -> Option<String> {
    if let Some(hit) = cache.get(guid) {
        return Some(hit.clone());
    }
    let short_cs = guid_to_script.get(guid)?;
    let short_name = short_cs.strip_prefix("CS.").unwrap_or(short_cs);
    let full = if let Some(cs_path) = guid_to_cs_path.get(guid)
        && let Ok(content) = fs::read_to_string(cs_path)
    {
        let ns = content.lines().take(60).find_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed.strip_prefix("namespace ")?;
            let ns = rest.trim_end_matches('{').trim_end_matches(';').trim();
            if ns.is_empty() {
                None
            } else {
                Some(ns.to_string())
            }
        });
        match ns {
            Some(n) => format!("CS.{}.{}", n, short_name),
            None => short_cs.clone(),
        }
    } else {
        short_cs.clone()
    };
    cache.insert(guid.to_string(), full.clone());
    Some(full)
}

struct RawPrefabVariantOverride {
    rel_file: String,
    prefab_name: String,
    line: usize,
    source_prefab_guid: Option<String>,
    lua_path_override: Option<String>,
    outlet_overrides: Vec<(String, String, usize)>,
}

fn record_class_prefab_link(
    source_index: &mut SourceIndex,
    binding: &LuaClassPrefabBinding,
    rel_file: &str,
    prefab_name: &str,
) {
    let sample_outlets: Vec<String> = binding.fields.keys().take(8).cloned().collect();
    let outlets: Vec<PrefabOutletPreview> = binding
        .fields
        .values()
        .take(32)
        .map(|f| PrefabOutletPreview {
            name: f.name.clone(),
            component_type: f.raw_component_type.clone(),
        })
        .collect();
    source_index.register_class_prefab(
        &binding.class_name,
        PrefabClassLink {
            file: rel_file.to_string(),
            line: binding.binding_loc.line,
            prefab_name: prefab_name.to_string(),
            outlet_count: binding.fields.len(),
            controller_type: binding.controller_type.clone(),
            sample_outlets,
            outlets,
        },
    );
}

fn parse_prefab_variant_overrides(
    content: &str,
    rel_file: &str,
    prefab_name: &str,
) -> Vec<RawPrefabVariantOverride> {
    let mut out = Vec::new();
    let mut in_instance = false;
    let mut inst_line = 1usize;
    let mut source_guid: Option<String> = None;
    let mut lua_path_override: Option<String> = None;
    let mut cur_prop_path: Option<(String, usize)> = None;
    let mut indexed_names: BTreeMap<usize, (String, usize)> = BTreeMap::new();
    let mut indexed_types: BTreeMap<usize, String> = BTreeMap::new();

    let flush_instance = |out: &mut Vec<RawPrefabVariantOverride>,
                          inst_line: usize,
                          source_guid: &mut Option<String>,
                          lua_path_override: &mut Option<String>,
                          indexed_names: &mut BTreeMap<usize, (String, usize)>,
                          indexed_types: &mut BTreeMap<usize, String>| {
        let mut outlet_overrides = Vec::new();
        for (idx, (name, line)) in std::mem::take(indexed_names) {
            let comp = indexed_types.remove(&idx).unwrap_or_default();
            if is_valid_ident(&name) {
                outlet_overrides.push((name, comp, line));
            }
        }
        indexed_types.clear();
        let lpath = lua_path_override.take();
        let sguid = source_guid.take();
        if lpath.is_some() || !outlet_overrides.is_empty() {
            out.push(RawPrefabVariantOverride {
                rel_file: rel_file.to_string(),
                prefab_name: prefab_name.to_string(),
                line: inst_line,
                source_prefab_guid: sguid,
                lua_path_override: lpath,
                outlet_overrides,
            });
        }
    };

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if let Some(header) = trimmed.strip_prefix("--- !u!") {
            if in_instance {
                flush_instance(
                    &mut out,
                    inst_line,
                    &mut source_guid,
                    &mut lua_path_override,
                    &mut indexed_names,
                    &mut indexed_types,
                );
            }
            let cid = header
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            in_instance = cid == 1001;
            inst_line = line_no;
            cur_prop_path = None;
            continue;
        }
        if !in_instance {
            continue;
        }
        if trimmed.starts_with("m_SourcePrefab:") {
            source_guid = extract_guid(trimmed);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("propertyPath:") {
            cur_prop_path = Some((rest.trim().to_string(), line_no));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("value:") {
            let val = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if let Some((ref pp, pline)) = cur_prop_path {
                if matches!(
                    pp.as_str(),
                    "UILuaPath" | "LuaPath" | "luaPath" | "LuaScript" | "ScriptPath"
                ) && !val.is_empty()
                {
                    lua_path_override = Some(val.to_string());
                    inst_line = pline;
                } else if let Some(after_data) = pp.strip_prefix("outletInfos.Array.data[")
                    && let Some((idx_str, suffix)) = after_data.split_once("].")
                    && let Ok(arr_idx) = idx_str.parse::<usize>()
                {
                    if suffix == "Name" && !val.is_empty() {
                        indexed_names.insert(arr_idx, (val.to_string(), pline));
                    } else if suffix == "ComponentType" {
                        indexed_types.insert(arr_idx, val.to_string());
                    }
                }
            }
            cur_prop_path = None;
        }
    }

    if in_instance {
        flush_instance(
            &mut out,
            inst_line,
            &mut source_guid,
            &mut lua_path_override,
            &mut indexed_names,
            &mut indexed_types,
        );
    }

    out
}

fn merge_lua_class_binding(
    map: &mut BTreeMap<String, LuaClassPrefabBinding>,
    incoming: LuaClassPrefabBinding,
) {
    match map.get_mut(&incoming.class_name) {
        Some(existing) => {
            if existing.controller_type.is_none() {
                existing.controller_type = incoming.controller_type;
            }
            existing.source_prefabs.extend(incoming.source_prefabs);
            for (k, v) in incoming.fields {
                existing.fields.entry(k).or_insert(v);
            }
        }
        None => {
            map.insert(incoming.class_name.clone(), incoming);
        }
    }
}

fn render_prefab_meta_lua(
    prefabs: &[PrefabUiInfo],
    lua_class_bindings: &BTreeMap<String, LuaClassPrefabBinding>,
    explicit_lua_class_fields: &BTreeMap<String, BTreeSet<String>>,
) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated by emmy_luals (Offline Unity .prefab YAML UI Node & LuaOutlet Indexer).\n\n");

    if prefabs.is_empty() && lua_class_bindings.is_empty() {
        return out;
    }

    // 1. Direct `LuaOutlet` (`outletInfos`) -> Lua UI class partial field augmentation!
    //    Allows UI scripts (`GameStartInit`, `StoreEntryDialog`, etc.) to access `self.Slider`,
    //    `self.TitleText`, `self.controller`, `self.gameObject`, `self.transform` with full
    //    type inference and Go-To-Definition to `.prefab` lines WITHOUT manual `---@field` annotations!
    //    Any field already explicitly declared via `---@field` in user Lua is skipped to guarantee
    //    ZERO `duplicate-doc-field` warnings on legacy-annotated files!
    if !lua_class_bindings.is_empty() {
        let mut emitted_header = false;

        for (cls_name, binding) in lua_class_bindings {
            let existing = explicit_lua_class_fields.get(cls_name);
            let has_explicit = |fname: &str| existing.map(|s| s.contains(fname)).unwrap_or(false);

            let mut lines_to_emit: Vec<String> = Vec::new();
            if let Some(ctrl_ty) = &binding.controller_type
                && !has_explicit("controller")
            {
                lines_to_emit.push(format!("---@field controller {}\n", ctrl_ty));
            }
            if !has_explicit("gameObject") {
                lines_to_emit.push("---@field gameObject CS.UnityEngine.GameObject\n".to_string());
            }
            if !has_explicit("transform") {
                lines_to_emit.push("---@field transform CS.UnityEngine.Transform\n".to_string());
            }
            for field in binding.fields.values() {
                if has_explicit(&field.name) {
                    continue;
                }
                let floc = SourceLocation::new(&field.rel_file, field.line, "prefab_outlet");
                lines_to_emit.push(format!(
                    "{}\n---@field {} {}\n",
                    floc.format_marker(),
                    field.name,
                    field.lua_type
                ));
            }

            if lines_to_emit.is_empty() {
                continue;
            }
            if !emitted_header {
                out.push_str("-- ============================================================\n");
                out.push_str("-- Prefab LuaOutlet -> Lua UI Class Bindings (Zero-Annotation)\n");
                out.push_str("-- ============================================================\n\n");
                emitted_header = true;
            }

            let prefab_list: Vec<&str> = binding
                .source_prefabs
                .iter()
                .take(4)
                .map(String::as_str)
                .collect();
            out.push_str(&binding.binding_loc.format_marker());
            out.push('\n');
            out.push_str(&format!(
                "--- Auto-bound from Unity Prefab LuaOutlet ({})\n",
                prefab_list.join(", ")
            ));
            out.push_str(&format!("---@class {}\n", cls_name));
            for l in lines_to_emit {
                out.push_str(&l);
            }
            out.push('\n');
        }
    }

    if prefabs.is_empty() {
        return out;
    }

    out.push_str("---@class PrefabUI\nPrefabUI = {}\n\n");

    let mut all_paths: BTreeMap<String, (String, String, usize)> = BTreeMap::new();

    for prefab in prefabs.iter().take(128) {
        let safe_name = prefab
            .prefab_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
            .collect::<String>();
        let loc = SourceLocation::new(&prefab.rel_file, 1, "prefab_node");
        out.push_str(&loc.format_marker());
        out.push('\n');
        out.push_str(&format!("---@class PrefabUI.{}\n", safe_name));
        for node in prefab.nodes.iter().take(48) {
            let nloc = SourceLocation::new(&prefab.rel_file, node.line, "prefab_node");
            out.push_str(&nloc.format_marker());
            out.push('\n');
            out.push_str(&format!(
                "---@field [\"{}\"] {}\n",
                node.path.replace('"', "\\\""),
                node.primary_component
            ));
            all_paths
                .entry(node.path.clone())
                .or_insert_with(|| (node.primary_component.clone(), prefab.rel_file.clone(), node.line));
        }
        out.push_str(&format!("PrefabUI.{} = {{}}\n\n", safe_name));
    }

    // Emit typed `FindUI` / `GetUI` helper overloads so `self:FindUI("Root/Btn_Start")`
    // automatically infers `CS.UnityEngine.UI.Button` and jumps to the `.prefab`!
    if !all_paths.is_empty() {
        for (path, (comp_ty, rel_file, line)) in all_paths.iter().take(256) {
            out.push_str(&SourceLocation::new(rel_file, *line, "prefab_node").format_marker());
            out.push('\n');
            out.push_str(&format!(
                "---@overload fun(path: \"{}\"): {}\n",
                path.replace('"', "\\\""),
                comp_ty
            ));
        }
        out.push_str("function FindUI(path) end\n\n");
    }

    out
}

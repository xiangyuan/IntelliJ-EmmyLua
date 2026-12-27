use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::oop_synth::write_if_changed;
use crate::project_detect::{is_ignored_dir, relative_posix_path};
use crate::source_index::{SourceIndex, SourceLocation};
use crate::unity_scan::is_valid_ident;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefabScanReport {
    pub scanned_prefabs: usize,
    pub extracted_nodes: usize,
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
struct PrefabUiInfo {
    prefab_name: String,
    rel_file: String,
    nodes: Vec<PrefabNode>,
}

/// Pure-Rust offline Unity `.prefab` YAML parser.
/// Reconstructs the `GameObject` / `Transform` / `RectTransform` hierarchy and attached
/// Unity/MonoBehaviour components (resolving script GUIDs via `.cs.meta`), emitting
/// `.emmy/generated/prefab_ui_meta.d.lua` with typed `FindUI` / `GetUI` overloads and
/// `-- @emmy-source: Assets/.../*.prefab:<line>` markers!
pub fn scan_unity_prefabs(
    workspace_root: &Path,
    unity_root: &Path,
    out_dir: &Path,
    source_index: &mut SourceIndex,
) -> Result<PrefabScanReport, std::io::Error> {
    let assets_dir = unity_root.join("Assets");
    if !assets_dir.is_dir() {
        return Ok(PrefabScanReport {
            scanned_prefabs: 0,
            extracted_nodes: 0,
            output_file: None,
            changed: false,
        });
    }

    // Single-pass walk over `Assets/` collecting BOTH `.cs.meta` script GUIDs and `.prefab` paths
    let mut guid_to_script: BTreeMap<String, String> = BTreeMap::new();
    let mut prefab_paths: Vec<std::path::PathBuf> = Vec::new();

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
                guid_to_script.insert(guid, format!("CS.{}", class_name));
            }
        } else if fname.ends_with(".prefab") {
            prefab_paths.push(path.to_path_buf());
        }
    }

    // Parse UI prefabs
    let mut prefabs: Vec<PrefabUiInfo> = Vec::new();
    let mut total_nodes = 0usize;

    for path in &prefab_paths {
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        // Skip binary prefabs or huge prefabs > 2MB
        if content.len() > 2 * 1024 * 1024 || !content.starts_with("%YAML") {
            continue;
        }
        // Only index UI prefabs (containing RectTransform `!u!224` or UI Button/Text/TMP)
        if !content.contains("!u!224 ")
            && !content.contains("m_OnClick:")
            && !content.contains("m_FontData:")
            && !content.contains("m_fontAsset:")
        {
            continue;
        }
        let rel = relative_posix_path(workspace_root, path);
        let prefab_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Prefab")
            .to_string();

        let nodes = parse_prefab_yaml(&content, &guid_to_script);
        if !nodes.is_empty() {
            for node in &nodes {
                let loc = SourceLocation::new(&rel, node.line, "prefab_node");
                // Store once under `UI:<path>` (Kotlin resolves FindUI / GetUI / Find against `UI:`)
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

    let rendered = render_prefab_meta_lua(&prefabs);
    fs::create_dir_all(out_dir)?;
    let out_file = out_dir.join("prefab_ui_meta.d.lua");
    let changed = write_if_changed(&out_file, &rendered)?;

    Ok(PrefabScanReport {
        scanned_prefabs: prefabs.len(),
        extracted_nodes: total_nodes,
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

fn render_prefab_meta_lua(prefabs: &[PrefabUiInfo]) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated by emmy_luals (Offline Unity .prefab YAML UI Node Indexer).\n\n");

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

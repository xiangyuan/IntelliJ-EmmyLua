use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::dotnet_meta::scan_unity_dotnet_assemblies;
use crate::oop_synth::write_if_changed;
use crate::project_detect::{
    collect_workspace_lua_files, find_enclosing_unity_root, is_ignored_dir, relative_posix_path,
};
use crate::source_index::{CsCallbackSite, SourceIndex, SourceLocation};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnityScanReport {
    pub scanned_cs_files: usize,
    pub scanned_wrap_files: usize,
    pub scanned_dlls: usize,
    pub extracted_types: usize,
    pub cs_source_locations: usize,
    #[serde(default)]
    pub cs_lua_globals: usize,
    pub emitted_core_unity_fallback: bool,
    pub unity_managed_dir: Option<String>,
    pub output_file: Option<String>,
    pub changed: bool,
}

#[derive(Debug, Clone)]
pub struct CsLuaGlobal {
    pub name: String,
    pub lua_type: String,
    pub doc: Option<String>,
    pub source_loc: SourceLocation,
}

#[derive(Debug, Clone)]
struct DeferredConstGlobalSet {
    const_expr: String,
    enclosing_class: Option<String>,
    lua_type: String,
    doc: Option<String>,
    source_loc: SourceLocation,
}

#[derive(Debug, Clone)]
struct CsGlobalWrapperMethod {
    class_short: String,
    method_name: String,
    key_param_idx: usize,
    val_param_idx: Option<usize>,
    default_lua_type: String,
}

#[derive(Debug, Default)]
struct CsLuaGlobalCollector {
    globals: BTreeMap<String, CsLuaGlobal>,
    dotted_globals: BTreeMap<String, CsLuaGlobal>,
    string_consts: BTreeMap<String, (String, SourceLocation, Option<String>)>,
    deferred_const_sets: Vec<DeferredConstGlobalSet>,
    wrappers: Vec<CsGlobalWrapperMethod>,
    add_buildins: BTreeMap<String, SourceLocation>,
    callbacks: BTreeMap<String, Vec<CsCallbackSite>>,
}

impl CsLuaGlobalCollector {
    fn insert_global(&mut self, entry: CsLuaGlobal) {
        if !is_valid_ident(&entry.name) || is_lua_builtin_or_reserved_global(&entry.name) {
            return;
        }
        match self.globals.get_mut(&entry.name) {
            Some(existing) => {
                // Upgrade `any` to a more specific type if another injection site specifies one
                if existing.lua_type == "any" && entry.lua_type != "any" {
                    existing.lua_type = entry.lua_type;
                }
                if existing.doc.is_none() && entry.doc.is_some() {
                    existing.doc = entry.doc;
                }
            }
            None => {
                self.globals.insert(entry.name.clone(), entry);
            }
        }
    }

    fn insert_dotted_global(&mut self, path: String, lua_type: String, doc: Option<String>, source_loc: SourceLocation) {
        let parts: Vec<&str> = path.split('.').collect();
        if parts.is_empty() || !parts.iter().all(|p| is_valid_ident(p)) {
            return;
        }
        if parts.len() == 1 {
            self.insert_global(CsLuaGlobal {
                name: parts[0].to_string(),
                lua_type,
                doc,
                source_loc,
            });
            return;
        }
        if is_lua_builtin_or_reserved_global(parts[0]) {
            return;
        }
        self.dotted_globals
            .entry(path.clone())
            .or_insert(CsLuaGlobal {
                name: path,
                lua_type,
                doc,
                source_loc,
            });
    }

    fn resolve_string_const(
        &self,
        expr: &str,
        enclosing_class: Option<&str>,
    ) -> Option<(String, Option<String>)> {
        let cleaned = expr.trim();
        if let Some((val, _, doc)) = self.string_consts.get(cleaned) {
            return Some((val.clone(), doc.clone()));
        }
        if let Some(cls) = enclosing_class {
            let qualified = format!("{}.{}", cls, cleaned);
            if let Some((val, _, doc)) = self.string_consts.get(&qualified) {
                return Some((val.clone(), doc.clone()));
            }
        }
        // Fallback: match `<ShortClass>.<Const>` suffix if caller wrote `Namespace.Class.Const`
        let parts: Vec<&str> = cleaned.split('.').collect();
        if parts.len() >= 2 {
            let short_key = format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1]);
            if let Some((val, _, doc)) = self.string_consts.get(&short_key) {
                return Some((val.clone(), doc.clone()));
            }
        }
        None
    }

    fn finalize_deferred_const_sets(&mut self) {
        let pending = std::mem::take(&mut self.deferred_const_sets);
        for item in pending {
            if let Some((resolved_name, const_doc)) =
                self.resolve_string_const(&item.const_expr, item.enclosing_class.as_deref())
            {
                let doc = item.doc.or(const_doc);
                if resolved_name.contains('.') {
                    self.insert_dotted_global(resolved_name, item.lua_type, doc, item.source_loc);
                } else {
                    self.insert_global(CsLuaGlobal {
                        name: resolved_name,
                        lua_type: item.lua_type,
                        doc,
                        source_loc: item.source_loc,
                    });
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsMethodOverload {
    pub params: Vec<(String, String)>,
    pub return_type: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct CsDocComment {
    pub summary: Option<String>,
    pub params: BTreeMap<String, String>,
    pub returns: Option<String>,
}

impl CsDocComment {
    fn is_empty(&self) -> bool {
        self.summary.is_none() && self.params.is_empty() && self.returns.is_none()
    }
}

#[derive(Debug, Default, Clone)]
pub struct CsTypeMeta {
    pub full_name: String,
    pub base_type: Option<String>,
    pub is_enum: bool,
    pub is_xlua_wrapped: bool,
    pub source_loc: Option<SourceLocation>,
    pub doc: Option<String>,
    pub fields: BTreeMap<String, String>,
    pub static_fields: BTreeMap<String, String>,
    pub field_locs: BTreeMap<String, SourceLocation>,
    pub field_docs: BTreeMap<String, String>,
    pub constructors: Vec<CsMethodOverload>,
    pub methods: BTreeMap<String, Vec<CsMethodOverload>>,
    pub static_methods: BTreeMap<String, Vec<CsMethodOverload>>,
    pub method_locs: BTreeMap<String, SourceLocation>,
    pub method_docs: BTreeMap<String, CsDocComment>,
}

pub fn scan_unity_xlua(
    workspace_root: &Path,
    out_dir: &Path,
) -> Result<UnityScanReport, std::io::Error> {
    let mut source_index = SourceIndex::default();
    let unity_root = find_enclosing_unity_root(workspace_root)
        .unwrap_or_else(|| workspace_root.to_path_buf());
    scan_unity_xlua_with_index(workspace_root, &unity_root, out_dir, None, &mut source_index)
}

pub fn scan_unity_xlua_with_index(
    workspace_root: &Path,
    unity_root: &Path,
    out_dir: &Path,
    unity_version: Option<&str>,
    source_index: &mut SourceIndex,
) -> Result<UnityScanReport, std::io::Error> {
    scan_unity_xlua_with_context(
        workspace_root,
        unity_root,
        out_dir,
        unity_version,
        &BTreeSet::new(),
        &BTreeSet::new(),
        source_index,
    )
}

pub fn scan_unity_xlua_with_context(
    workspace_root: &Path,
    unity_root: &Path,
    out_dir: &Path,
    unity_version: Option<&str>,
    extra_cs_refs: &BTreeSet<String>,
    known_lua_classes: &BTreeSet<String>,
    source_index: &mut SourceIndex,
) -> Result<UnityScanReport, std::io::Error> {
    let assets_dir = unity_root.join("Assets");
    let scan_root = if assets_dir.is_dir() {
        assets_dir.as_path()
    } else {
        unity_root
    };

    // Fast pre-scan of workspace Lua files (both `CS.*` code refs and `---@type`/`---@field` doc refs)
    // merged with `LuaOutlet` `ComponentType` references from `.prefab` files!
    let mut referenced_cs_prefixes = collect_lua_referenced_cs_prefixes(workspace_root);
    for raw in extra_cs_refs {
        insert_cs_prefix_chain(&mut referenced_cs_prefixes, raw);
    }

    let mut types: BTreeMap<String, CsTypeMeta> = BTreeMap::new();

    // 1. Parse real .NET DLL metadata first (Library/ScriptAssemblies/*.dll + Unity Managed DLLs)
    //    so we get 100% accurate overloads, constructors, properties, and UnityEngine types offline!
    let dll_stats = scan_unity_dotnet_assemblies(
        unity_root,
        unity_version,
        &referenced_cs_prefixes,
        &mut types,
    );

    // 2. Scan `.cs` source files & xLua `*Wrap.cs` files to:
    //    (a) attach exact `Assets/.../*.cs:<line>` (or `../../Assets/.../*.cs:<line>`) source locations!
    //    (b) populate project C# types even before Unity has compiled Library/ScriptAssemblies/*.dll!
    //    (c) extract C# -> Lua global variable injections (`Global.Set`, `xlua_setglobal`,
    //        `SetGlobal`, `AddBuildin`, `Global["..."] =`, and discovered wrapper helpers like `SyncToLua`)!
    let mut scanned_cs_files = 0usize;
    let mut scanned_wrap_files = 0usize;
    let mut cs_globals = CsLuaGlobalCollector::default();
    let mut cs_source_paths: Vec<(std::path::PathBuf, String)> = Vec::new();

    for entry in WalkDir::new(scan_root)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !file_name.ends_with(".cs") {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let rel = relative_posix_path(workspace_root, path);

        if file_name.ends_with("Wrap.cs") && content.contains("Utils.RegisterFunc") {
            scanned_wrap_files += 1;
            parse_xlua_wrap_file(&content, &mut types);
        } else {
            scanned_cs_files += 1;
            parse_cs_source_file(&content, &rel, &mut types, &mut cs_globals);
            if !(rel.contains("/Editor/") || rel.starts_with("Editor/")) {
                cs_source_paths.push((path.to_path_buf(), rel));
            }
        }
    }

    // Pass 2: resolve constant-key `Global.Set(MY_CONST, ...)` and any discovered C# helper
    // wrappers (e.g. `DeviceABTest.SyncToLua(DeviceABTest.StartupHideSplashImageLuaKey, group)`)
    cs_globals.finalize_deferred_const_sets();
    if !cs_globals.wrappers.is_empty() {
        resolve_wrapper_global_calls(&cs_source_paths, &mut cs_globals);
    }

    // 3. Register EVERY C# type/method/field and C#-injected Lua global in `SourceIndex`
    let mut cs_source_locations = 0usize;
    for meta in types.values() {
        let cs_class = format!("CS.{}", meta.full_name);
        if let Some(loc) = &meta.source_loc {
            source_index.register_symbol_overwrite(&cs_class, loc.clone().with_owner(&cs_class));
            cs_source_locations += 1;
        }
        let mut owned_members: Vec<String> = Vec::new();
        for (fname, floc) in &meta.field_locs {
            let owned = floc.clone().with_owner(&cs_class);
            source_index.register_symbol_overwrite(format!("{}.{}", cs_class, fname), owned);
            owned_members.push(fname.clone());
            cs_source_locations += 1;
        }
        for (mname, mloc) in &meta.method_locs {
            let owned = mloc.clone().with_owner(&cs_class);
            source_index.register_symbol_overwrite(format!("{}.{}", cs_class, mname), owned.clone());
            source_index.register_member(mname, owned);
            owned_members.push(mname.clone());
            cs_source_locations += 1;
        }
        if !owned_members.is_empty() {
            source_index.register_class_members(&cs_class, owned_members);
        }
    }

    for g in cs_globals.globals.values() {
        source_index.register_symbol(&g.name, g.source_loc.clone());
        cs_source_locations += 1;
    }
    for g in cs_globals.dotted_globals.values() {
        source_index.register_symbol(&g.name, g.source_loc.clone());
        cs_source_locations += 1;
    }
    for (method_name, sites) in &cs_globals.callbacks {
        for site in sites {
            source_index.register_cs_callback(method_name, site.clone());
        }
    }
    for (bname, bloc) in &cs_globals.add_buildins {
        source_index.register_symbol(bname, bloc.clone());
        cs_source_locations += 1;
    }

    let cs_lua_globals_count =
        cs_globals.globals.len() + cs_globals.dotted_globals.len() + cs_globals.add_buildins.len();

    let editor_api_exists = has_editor_exported_unity_api(workspace_root);
    let dll_has_unity_core = types.contains_key("UnityEngine.GameObject");
    let emit_core_fallback = !editor_api_exists && !dll_has_unity_core;

    // Ensure common Unity UI / TMPro types referenced by Prefab LuaOutlets or Lua doc comments
    // (e.g. `UnityEngine.UI.Slider`, `TMPro.TextMeshProUGUI`, `UnityEngine.CanvasGroup`) always
    // exist even when Unity Editor Managed DLLs are not installed locally!
    if !editor_api_exists {
        ensure_missing_unity_ui_types(&mut types, &referenced_cs_prefixes, emit_core_fallback);
    }

    // On massive Unity repos (2,000+ C# classes), emit all Lua-referenced CS namespaces,
    // LuaOutlet component types, xLua-wrapped types, and core UnityEngine/UI/TMPro types so
    // `unity_xlua_scan.d.lua` stays lean and fast while `source_index.json` covers 100%!
    let emitted_types = filter_emitted_cs_types(&types, &referenced_cs_prefixes);
    let rendered = render_unity_xlua_meta(
        &emitted_types,
        &cs_globals,
        known_lua_classes,
        emit_core_fallback,
    );

    fs::create_dir_all(out_dir)?;
    let out_file = out_dir.join("unity_xlua_scan.d.lua");
    let changed = write_if_changed(&out_file, &rendered)?;

    Ok(UnityScanReport {
        scanned_cs_files,
        scanned_wrap_files,
        scanned_dlls: dll_stats.scanned_dlls,
        extracted_types: emitted_types.len(),
        cs_source_locations,
        cs_lua_globals: cs_lua_globals_count,
        emitted_core_unity_fallback: emit_core_fallback,
        unity_managed_dir: dll_stats.unity_managed_dir,
        output_file: Some(out_file.to_string_lossy().to_string()),
        changed,
    })
}

fn insert_cs_prefix_chain(prefixes: &mut BTreeSet<String>, raw_chain: &str) {
    let chain = raw_chain
        .trim()
        .trim_start_matches("CS.")
        .trim_end_matches('.');
    if chain.is_empty() {
        return;
    }
    let parts: Vec<&str> = chain.split('.').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() || !parts.iter().all(|p| is_valid_ident(p)) {
        return;
    }
    prefixes.insert(chain.to_string());
    if let Some(first) = parts.first() {
        prefixes.insert((*first).to_string());
    }
    if parts.len() >= 2 {
        prefixes.insert(format!("{}.{}", parts[0], parts[1]));
    }
    if parts.len() >= 3 {
        prefixes.insert(format!("{}.{}.{}", parts[0], parts[1], parts[2]));
    }
}

pub fn collect_lua_referenced_cs_prefixes(workspace_root: &Path) -> BTreeSet<String> {
    let mut prefixes = BTreeSet::new();
    for path in collect_workspace_lua_files(workspace_root) {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if content.contains("CS.") {
            let bytes = content.as_bytes();
            let mut i = 0usize;
            while let Some(pos) = content[i..].find("CS.") {
                let start = i + pos + 3;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'_'
                        || bytes[end] == b'.')
                {
                    end += 1;
                }
                let chain = content[start..end].trim_end_matches('.');
                insert_cs_prefix_chain(&mut prefixes, chain);
                i = end.max(start);
            }
        }

        // Also scan EmmyLua doc annotations (`---@field`, `---@type`, `---@param`, `---@return`)
        // for C# type names written WITHOUT `CS.` (e.g. `UnityEngine.RectTransform`, `CustomText`,
        // `Engine.Lib.AppVersion`, `TMPro.TextMeshProUGUI`)!
        if content.contains("---@") {
            for raw_line in content.lines() {
                let trimmed = raw_line.trim();
                let doc_body = if let Some(r) = trimmed.strip_prefix("---@type ") {
                    Some(r)
                } else if let Some(r) = trimmed.strip_prefix("---@return ") {
                    Some(r)
                } else if let Some(r) = trimmed.strip_prefix("---@field ") {
                    // Skip field name token
                    r.trim_start().split_once(char::is_whitespace).map(|(_, rest)| rest)
                } else if let Some(r) = trimmed.strip_prefix("---@param ") {
                    r.trim_start().split_once(char::is_whitespace).map(|(_, rest)| rest)
                } else {
                    None
                };
                if let Some(body) = doc_body {
                    let type_tok = body
                        .trim_start()
                        .split(|c: char| c.is_whitespace() || c == '@' || c == ',' || c == '#')
                        .next()
                        .unwrap_or("");
                    for union_part in type_tok.split('|') {
                        let clean = union_part
                            .trim()
                            .trim_end_matches('?')
                            .trim_end_matches("[]");
                        if clean.contains('.') || (clean.len() >= 3 && clean.as_bytes()[0].is_ascii_uppercase()) {
                            insert_cs_prefix_chain(&mut prefixes, clean);
                        }
                    }
                }
            }
        }
    }
    prefixes
}

fn filter_emitted_cs_types<'a>(
    all_types: &'a BTreeMap<String, CsTypeMeta>,
    referenced_cs_prefixes: &BTreeSet<String>,
) -> BTreeMap<String, &'a CsTypeMeta> {
    const FULL_EMIT_THRESHOLD: usize = 600;
    const MAX_EMITTED_TYPES: usize = 1200;

    if all_types.len() <= FULL_EMIT_THRESHOLD || referenced_cs_prefixes.is_empty() {
        return all_types
            .iter()
            .take(MAX_EMITTED_TYPES)
            .map(|(k, v)| (k.clone(), v))
            .collect();
    }

    let mut tier1_referenced: Vec<(&String, &'a CsTypeMeta)> = Vec::new();
    let mut tier2_core_or_wrapped: Vec<(&String, &'a CsTypeMeta)> = Vec::new();
    let mut tier3_ns_root: Vec<(&String, &'a CsTypeMeta)> = Vec::new();

    for (full_name, meta) in all_types {
        let parts: Vec<&str> = full_name.split('.').collect();
        let matches_ref = referenced_cs_prefixes.contains(full_name)
            || (parts.len() >= 2
                && referenced_cs_prefixes.contains(&format!("{}.{}", parts[0], parts[1])))
            || (parts.len() == 1 && referenced_cs_prefixes.contains(parts[0]));
        let is_core_unity = matches!(
            parts.first().copied(),
            Some("UnityEngine") | Some("TMPro")
        );

        if matches_ref {
            tier1_referenced.push((full_name, meta));
        } else if meta.is_xlua_wrapped || is_core_unity {
            tier2_core_or_wrapped.push((full_name, meta));
        } else if let Some(first) = parts.first()
            && referenced_cs_prefixes.contains(*first)
        {
            tier3_ns_root.push((full_name, meta));
        }
    }

    let mut selected: BTreeMap<String, &'a CsTypeMeta> = BTreeMap::new();
    for (k, v) in tier1_referenced {
        if selected.len() >= MAX_EMITTED_TYPES {
            break;
        }
        selected.insert(k.clone(), v);
    }

    // Keep base types of referenced types so inheritance chains stay unbroken
    let base_names: Vec<String> = selected
        .values()
        .filter_map(|m| m.base_type.clone())
        .collect();
    for b in base_names {
        if let Some(bm) = all_types.get(&b) {
            selected.entry(b).or_insert(bm);
        }
    }

    for (k, v) in tier2_core_or_wrapped.into_iter().chain(tier3_ns_root) {
        if selected.len() >= MAX_EMITTED_TYPES {
            break;
        }
        selected.entry(k.clone()).or_insert(v);
    }

    selected
}

fn has_editor_exported_unity_api(workspace_root: &Path) -> bool {
    let api_dir = workspace_root.join(".emmy").join("unity-api");
    if !api_dir.is_dir() {
        return false;
    }
    fs::read_dir(api_dir)
        .ok()
        .map(|mut entries| {
            entries.any(|e| {
                e.ok()
                    .and_then(|entry| entry.file_name().to_str().map(|s| s.ends_with(".lua")))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

fn parse_xlua_wrap_file(content: &str, types: &mut BTreeMap<String, CsTypeMeta>) {
    let Some(type_name) = extract_between(content, "typeof(", ")")
        .map(|s| s.trim().trim_start_matches("global::").to_string())
        .filter(|s| !s.is_empty() && !s.contains('<'))
    else {
        return;
    };

    let entry = types
        .entry(type_name.clone())
        .or_insert_with(|| CsTypeMeta {
            full_name: type_name.clone(),
            ..Default::default()
        });
    entry.is_xlua_wrapped = true;

    for line in content.lines() {
        let trimmed = line.trim();
        if !trimmed.contains("Utils.RegisterFunc(") {
            continue;
        }
        let Some(member_name) = extract_quoted_string_in_register_func(trimmed) else {
            continue;
        };
        if !is_valid_ident(&member_name) {
            continue;
        }
        if trimmed.contains("Utils.METHOD_IDX") {
            entry
                .methods
                .entry(member_name)
                .or_insert_with(|| {
                    vec![CsMethodOverload {
                        params: vec![("...".to_string(), "any".to_string())],
                        return_type: Some("any".to_string()),
                    }]
                });
        } else if trimmed.contains("Utils.GETTER_IDX") || trimmed.contains("Utils.SETTER_IDX") {
            entry
                .fields
                .entry(member_name)
                .or_insert_with(|| "any".to_string());
        } else if trimmed.contains("Utils.CLS_IDX") {
            entry
                .static_methods
                .entry(member_name)
                .or_insert_with(|| {
                    vec![CsMethodOverload {
                        params: vec![("...".to_string(), "any".to_string())],
                        return_type: Some("any".to_string()),
                    }]
                });
        } else if trimmed.contains("Utils.CLS_GETTER_IDX")
            || trimmed.contains("Utils.CLS_SETTER_IDX")
        {
            entry
                .static_fields
                .entry(member_name)
                .or_insert_with(|| "any".to_string());
        }
    }
}

/// Scans project C# scripts to record exact `file:line` source locations for Go-To-Definition,
/// extract C# XML doc comments (`/// <summary>`, `<param>`, `<returns>`) for Lua hover docs,
/// extract C# -> Lua global variable injections (`Global.Set`, `xlua_setglobal`, `AddBuildin`, etc.),
/// AND extract member signatures even when DLLs haven't been compiled yet.
fn parse_cs_source_file(
    content: &str,
    rel_path: &str,
    types: &mut BTreeMap<String, CsTypeMeta>,
    cs_globals: &mut CsLuaGlobalCollector,
) {
    let mut current_namespace = String::new();
    let mut current_type: Option<String> = None;
    let mut current_type_short: Option<String> = None;
    let mut type_brace_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut pending_xlua_attr = false;
    let mut pending_xml_doc_lines: Vec<String> = Vec::new();
    let mut pending_plain_comment_lines: Vec<String> = Vec::new();
    let mut active_method: Option<(String, Vec<(String, String)>, i32)> = None;
    let is_editor_script = rel_path.contains("/Editor/") || rel_path.starts_with("Editor/");
    if is_editor_script {
        return;
    }

    let all_lines: Vec<&str> = content.lines().collect();

    for (line_idx, &raw_line) in all_lines.iter().enumerate() {
        let line_no = line_idx + 1;
        let trimmed_raw = raw_line.trim();

        // Capture C# XML documentation comments (`/// ...`) directly preceding declarations
        if let Some(doc_rest) = trimmed_raw.strip_prefix("///") {
            pending_xml_doc_lines.push(doc_rest.trim().to_string());
            pending_plain_comment_lines.clear();
            continue;
        }

        // Capture plain `// ...` comments directly preceding statements (e.g., before `Global.Set(...)`)
        if let Some(comment_rest) = trimmed_raw.strip_prefix("//") {
            let text = comment_rest.trim();
            if !text.is_empty() {
                if pending_plain_comment_lines.len() >= 3 {
                    pending_plain_comment_lines.remove(0);
                }
                pending_plain_comment_lines.push(text.to_string());
            }
            continue;
        }

        if trimmed_raw.is_empty() {
            // Blank line separates detached comment blocks from declarations
            if !pending_xlua_attr {
                pending_xml_doc_lines.clear();
            }
            pending_plain_comment_lines.clear();
            continue;
        }

        // Preserve pending XML doc across C# attributes (`[LuaCallCSharp]`, `[SerializeField]`, etc.)
        if trimmed_raw.starts_with('[') && trimmed_raw.ends_with(']') {
            if trimmed_raw.contains("LuaCallCSharp")
                || trimmed_raw.contains("CSharpCallLua")
                || trimmed_raw.contains("Hotfix")
                || trimmed_raw.contains("GCOptimize")
                || trimmed_raw.contains("Puerts.Typing")
                || trimmed_raw.contains("[Typing]")
            {
                pending_xlua_attr = true;
            }
            continue;
        }

        let (code_part, trailing_comment) = split_cs_code_and_comment(raw_line);
        let line = code_part.trim();
        if line.is_empty() {
            continue;
        }

        let stmt_doc = trailing_comment
            .map(|c| c.to_string())
            .or_else(|| {
                if pending_plain_comment_lines.is_empty() {
                    None
                } else {
                    Some(pending_plain_comment_lines.join("\n"))
                }
            });

        // Extract `const string` / `static readonly string` constants for Pass-2 indirect key resolution
        if line.contains("const string ") || line.contains("readonly string ") {
            if let Some((const_name, const_val)) = parse_cs_string_const(line) {
                let loc = SourceLocation::new(rel_path, line_no, "cs_field");
                let cdoc = stmt_doc.clone();
                if let Some(ref short_cls) = current_type_short {
                    cs_globals.string_consts.insert(
                        format!("{}.{}", short_cls, const_name),
                        (const_val.clone(), loc.clone(), cdoc.clone()),
                    );
                }
                if let Some(ref full_cls) = current_type {
                    cs_globals.string_consts.insert(
                        format!("{}.{}", full_cls, const_name),
                        (const_val.clone(), loc.clone(), cdoc.clone()),
                    );
                }
                cs_globals
                    .string_consts
                    .entry(const_name)
                    .or_insert((const_val, loc, cdoc));
            }
        }

        // Extract C# -> Lua global injections on ANY executable line
        extract_cs_lua_globals_from_line(
            line,
            &all_lines,
            line_idx,
            rel_path,
            line_no,
            stmt_doc.as_deref(),
            current_type_short.as_deref(),
            active_method.as_ref().map(|(m, p, _)| (m.as_str(), p.as_slice())),
            cs_globals,
        );

        pending_plain_comment_lines.clear();

        if line.contains("[LuaCallCSharp")
            || line.contains("[XLua.LuaCallCSharp")
            || line.contains("[Hotfix")
            || line.contains("[Puerts.Typing")
        {
            pending_xlua_attr = true;
        }

        if let Some(ns) = parse_namespace_decl(line) {
            current_namespace = ns;
            pending_xml_doc_lines.clear();
        }

        if current_type.is_none() {
            if let Some((kind, name, base)) = parse_type_decl(line) {
                let short_name = name.clone();
                let full_name = if current_namespace.is_empty() {
                    name
                } else {
                    format!("{}.{}", current_namespace, name)
                };
                let already_from_dll = types.contains_key(&full_name);
                let was_xlua_attr = pending_xlua_attr;
                let parsed_doc = parse_cs_xml_doc(&pending_xml_doc_lines);
                pending_xml_doc_lines.clear();
                let should_capture = already_from_dll
                    || was_xlua_attr
                    || kind == "enum"
                    || base
                        .as_deref()
                        .map(|b| b.contains("MonoBehaviour") || b.contains("ScriptableObject"))
                        .unwrap_or(false)
                    || content.contains("LuaCallCSharp")
                    || content.contains(" class ")
                    || content.contains(" struct ");
                pending_xlua_attr = false;

                if should_capture {
                    let base_resolved = base.map(|b| resolve_cs_type_name(&b, &current_namespace));
                    let entry = types
                        .entry(full_name.clone())
                        .or_insert_with(|| CsTypeMeta {
                            full_name: full_name.clone(),
                            base_type: base_resolved.clone(),
                            is_enum: kind == "enum",
                            ..Default::default()
                        });
                    if entry.base_type.is_none() {
                        entry.base_type = base_resolved;
                    }
                    entry.is_enum = entry.is_enum || kind == "enum";
                    entry.is_xlua_wrapped = entry.is_xlua_wrapped || was_xlua_attr;
                    entry.source_loc = Some(SourceLocation::new(rel_path, line_no, "cs_class"));
                    if entry.doc.is_none() && parsed_doc.summary.is_some() {
                        entry.doc = parsed_doc.summary;
                    }
                    current_type = Some(full_name);
                    current_type_short = Some(short_name);
                    type_brace_depth = brace_depth + 1;
                }
            }
        } else if let Some(ref active_type) = current_type
            && brace_depth == type_brace_depth
        {
            if let Some((mname, mparams)) = parse_any_cs_method_header(line, &current_namespace) {
                active_method = Some((mname, mparams, brace_depth + 1));
            }
            if let Some(meta) = types.get_mut(active_type) {
                let parsed_doc = parse_cs_xml_doc(&pending_xml_doc_lines);
                pending_xml_doc_lines.clear();
                if meta.is_enum {
                    parse_enum_members(line, rel_path, line_no, parsed_doc.summary.as_deref(), meta);
                } else {
                    parse_cs_member_line(line, &current_namespace, rel_path, line_no, parsed_doc, meta);
                }
            } else {
                pending_xml_doc_lines.clear();
            }
        } else if !line.starts_with('{') && !line.starts_with('}') {
            pending_xml_doc_lines.clear();
        }

        for ch in line.chars() {
            match ch {
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    if let Some((_, _, m_depth)) = &active_method
                        && brace_depth < *m_depth
                    {
                        active_method = None;
                    }
                    if current_type.is_some() && brace_depth < type_brace_depth {
                        current_type = None;
                        current_type_short = None;
                        active_method = None;
                        pending_xml_doc_lines.clear();
                    }
                }
                _ => {}
            }
        }
    }
}

fn parse_cs_xml_doc(lines: &[String]) -> CsDocComment {
    if lines.is_empty() {
        return CsDocComment::default();
    }
    let joined = lines.join("\n");
    let mut doc = CsDocComment::default();

    // Extract `<summary>...</summary>` (or fall back to plain `///` lines if no XML tags)
    if let Some(summary_raw) = extract_xml_tag_body(&joined, "summary") {
        let cleaned = clean_xml_doc_text(&summary_raw);
        if !cleaned.is_empty() {
            doc.summary = Some(cleaned);
        }
    } else if !joined.contains('<') {
        let cleaned = clean_xml_doc_text(&joined);
        if !cleaned.is_empty() {
            doc.summary = Some(cleaned);
        }
    }

    // Extract `<returns>...</returns>`
    if let Some(ret_raw) = extract_xml_tag_body(&joined, "returns") {
        let cleaned = clean_xml_doc_text(&ret_raw);
        if !cleaned.is_empty() {
            doc.returns = Some(cleaned);
        }
    }

    // Extract all `<param name="foo">...</param>`
    let mut cursor = 0usize;
    while let Some(rel_start) = joined[cursor..].find("<param ") {
        let tag_start = cursor + rel_start;
        let Some(rel_tag_end) = joined[tag_start..].find('>') else {
            break;
        };
        let tag_header = &joined[tag_start..tag_start + rel_tag_end];
        let body_start = tag_start + rel_tag_end + 1;
        let Some(rel_close) = joined[body_start..].find("</param>") else {
            break;
        };
        let body = &joined[body_start..body_start + rel_close];
        if let Some(pname) = extract_xml_attr(tag_header, "name") {
            let cleaned = clean_xml_doc_text(body);
            if !pname.is_empty() && !cleaned.is_empty() {
                doc.params.insert(pname, cleaned);
            }
        }
        cursor = body_start + rel_close + "</param>".len();
    }

    doc
}

fn extract_xml_tag_body(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)?;
    Some(text[start..start + end].to_string())
}

fn extract_xml_attr(tag_header: &str, attr: &str) -> Option<String> {
    let pat_dq = format!("{}=\"", attr);
    if let Some(idx) = tag_header.find(&pat_dq) {
        let rest = &tag_header[idx + pat_dq.len()..];
        if let Some(end) = rest.find('"') {
            return Some(rest[..end].trim().to_string());
        }
    }
    let pat_sq = format!("{}='", attr);
    if let Some(idx) = tag_header.find(&pat_sq) {
        let rest = &tag_header[idx + pat_sq.len()..];
        if let Some(end) = rest.find('\'') {
            return Some(rest[..end].trim().to_string());
        }
    }
    None
}

fn clean_xml_doc_text(raw: &str) -> String {
    // Convert `<see cref="Foo.Bar"/>` -> `` `Foo.Bar` `` and `<c>x</c>` -> `` `x` ``
    let mut s = raw.to_string();
    while let Some(start) = s.find("<see ") {
        let Some(rel_end) = s[start..].find("/>") else {
            break;
        };
        let tag = &s[start..start + rel_end + 2];
        let replacement = extract_xml_attr(tag, "cref")
            .map(|c| format!("`{}`", c.trim_start_matches("T:").trim_start_matches("M:")))
            .unwrap_or_default();
        s.replace_range(start..start + rel_end + 2, &replacement);
    }
    while let Some(start) = s.find("<paramref ") {
        let Some(rel_end) = s[start..].find("/>") else {
            break;
        };
        let tag = &s[start..start + rel_end + 2];
        let replacement = extract_xml_attr(tag, "name")
            .map(|c| format!("`{}`", c))
            .unwrap_or_default();
        s.replace_range(start..start + rel_end + 2, &replacement);
    }
    s = s
        .replace("<c>", "`")
        .replace("</c>", "`")
        .replace("<para>", "\n")
        .replace("</para>", "\n");

    // Strip any remaining XML tags cleanly
    let mut no_tags = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => no_tags.push(ch),
            _ => {}
        }
    }

    let decoded = no_tags
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&apos;", "'");

    let cleaned_lines: Vec<String> = decoded
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect();
    cleaned_lines.join("\n")
}

fn parse_namespace_decl(line: &str) -> Option<String> {
    let rest = line.strip_prefix("namespace ")?.trim();
    let ns = rest
        .trim_end_matches('{')
        .trim_end_matches(';')
        .trim();
    if ns.is_empty() {
        None
    } else {
        Some(ns.to_string())
    }
}

fn parse_type_decl(line: &str) -> Option<(&'static str, String, Option<String>)> {
    if !line.starts_with("public ") {
        return None;
    }
    let tokens: Vec<&str> = line.split_whitespace().collect();
    for (idx, tok) in tokens.iter().enumerate() {
        let kind = match *tok {
            "class" => "class",
            "struct" => "struct",
            "interface" => "interface",
            "enum" => "enum",
            _ => continue,
        };
        let raw_name = *tokens.get(idx + 1)?;
        let name = raw_name
            .split(['<', ':', '{'])
            .next()?
            .trim()
            .to_string();
        if !is_valid_ident(&name) {
            return None;
        }
        let base = if let Some(colon_pos) = line.find(':') {
            let after_colon = line[colon_pos + 1..].trim();
            after_colon
                .split([',', '{'])
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with("where "))
                .map(|s| s.split('<').next().unwrap_or(s).trim().to_string())
        } else {
            None
        };
        return Some((kind, name, base));
    }
    None
}

fn parse_enum_members(
    line: &str,
    rel_path: &str,
    line_no: usize,
    summary: Option<&str>,
    meta: &mut CsTypeMeta,
) {
    let cleaned = line.trim_matches(|c| c == '{' || c == '}').trim();
    if cleaned.is_empty() || cleaned.starts_with('[') {
        return;
    }
    let parts: Vec<&str> = cleaned.split(',').filter(|p| !p.trim().is_empty()).collect();
    for part in &parts {
        let ident = part.split('=').next().map(str::trim).unwrap_or("");
        if is_valid_ident(ident) {
            meta.static_fields
                .entry(ident.to_string())
                .or_insert_with(|| format!("CS.{}", meta.full_name));
            meta.field_locs
                .entry(ident.to_string())
                .or_insert_with(|| SourceLocation::new(rel_path, line_no, "cs_field"));
            if parts.len() == 1
                && let Some(doc) = summary
            {
                meta.field_docs
                    .entry(ident.to_string())
                    .or_insert_with(|| doc.to_string());
            }
        }
    }
}

fn parse_cs_member_line(
    line: &str,
    ns: &str,
    rel_path: &str,
    line_no: usize,
    doc: CsDocComment,
    meta: &mut CsTypeMeta,
) {
    if !line.starts_with("public ") {
        return;
    }
    if line.contains(" class ")
        || line.contains(" struct ")
        || line.contains(" enum ")
        || line.contains(" interface ")
        || line.contains(" delegate ")
    {
        return;
    }

    let is_static = line.contains(" static ") || line.contains(" const ");
    let mut rest = line.trim_start_matches("public ").trim();
    for modifier in [
        "static ",
        "const ",
        "readonly ",
        "virtual ",
        "override ",
        "abstract ",
        "sealed ",
        "new ",
        "extern ",
        "async ",
        "unsafe ",
    ] {
        while let Some(stripped) = rest.strip_prefix(modifier) {
            rest = stripped.trim();
        }
    }

    // Method: `<RetType> <Name>(<Params>)` — only match `(` appearing BEFORE `{` or `=`
    // so single-line C# properties like `public static long UtcSeconds { get { return (long)... } }`
    // are parsed as properties instead of a bogus `return()` method!
    let body_start = rest.find(['{', '=']);
    if let Some(lparen) = rest.find('(')
        && body_start.map(|p| lparen < p).unwrap_or(true)
        && let Some(rparen) = rest[lparen + 1..].find(')')
    {
        let before_paren = rest[..lparen].trim();
        let params_str = &rest[lparen + 1..lparen + 1 + rparen];
        let mut split = before_paren.rsplitn(2, char::is_whitespace);
        let raw_name = split.next().unwrap_or("").trim();
        let raw_ret = split.next().unwrap_or("").trim();
        let method_name = raw_name.split('<').next().unwrap_or(raw_name).trim();
        if !raw_ret.is_empty() && is_valid_ident(method_name) && !is_lua_keyword(method_name) {
            meta.method_locs
                .entry(method_name.to_string())
                .or_insert_with(|| SourceLocation::new(rel_path, line_no, "cs_method"));
            if !doc.is_empty() {
                meta.method_docs.entry(method_name.to_string()).or_insert(doc);
            }

            let return_type = map_cs_return_type(raw_ret, ns);
            let params = parse_cs_params(params_str, ns);
            let overload = CsMethodOverload {
                params,
                return_type,
            };
            let target = if is_static {
                &mut meta.static_methods
            } else {
                &mut meta.methods
            };
            let entry = target.entry(method_name.to_string()).or_default();
            if entry.is_empty() {
                entry.push(overload);
            }
            return;
        }
    }

    // Property or field
    let before_body = rest
        .split(['{', '=', ';'])
        .next()
        .map(str::trim)
        .unwrap_or("");
    let mut split = before_body.rsplitn(2, char::is_whitespace);
    let field_name = split.next().unwrap_or("").trim();
    let field_type = split.next().unwrap_or("").trim();
    if !field_type.is_empty() && is_valid_ident(field_name) && !is_lua_keyword(field_name) {
        meta.field_locs
            .entry(field_name.to_string())
            .or_insert_with(|| SourceLocation::new(rel_path, line_no, "cs_field"));
        if let Some(summary) = doc.summary {
            meta.field_docs.entry(field_name.to_string()).or_insert(summary);
        }
        let lua_ty = map_cs_type_to_lua(field_type, ns);
        if is_static {
            meta.static_fields.entry(field_name.to_string()).or_insert(lua_ty);
        } else {
            meta.fields.entry(field_name.to_string()).or_insert(lua_ty);
        }
    }
}

fn parse_cs_params(params_str: &str, ns: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if params_str.trim().is_empty() {
        return out;
    }
    for raw_param in params_str.split(',') {
        let mut p = raw_param.trim();
        for kw in ["ref ", "out ", "in ", "params ", "this "] {
            if let Some(stripped) = p.strip_prefix(kw) {
                p = stripped.trim();
            }
        }
        let is_opt = p.contains('=');
        let p_no_default = p.split('=').next().unwrap_or(p).trim();
        let mut parts = p_no_default.rsplitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or("").trim();
        let ty = parts.next().unwrap_or("").trim();
        if is_valid_ident(name) && !ty.is_empty() {
            let safe_name = sanitize_lua_param_name(name);
            let final_name = if is_opt {
                format!("{}?", safe_name)
            } else {
                safe_name
            };
            out.push((final_name, map_cs_type_to_lua(ty, ns)));
        }
    }
    out
}

pub fn sanitize_lua_param_name(name: &str) -> String {
    match name {
        "end" | "local" | "function" | "repeat" | "until" | "then" | "do" | "in" | "and" | "or"
        | "not" | "nil" | "true" | "false" | "if" | "else" | "elseif" | "for" | "while"
        | "return" | "break" | "goto" => format!("{}_", name),
        _ => name.to_string(),
    }
}

fn map_cs_return_type(raw: &str, ns: &str) -> Option<String> {
    let t = raw.trim();
    if t == "void" || t == "System.Void" {
        None
    } else {
        Some(map_cs_type_to_lua(t, ns))
    }
}

fn map_cs_type_to_lua(raw: &str, _ns: &str) -> String {
    let t = raw.trim().trim_end_matches('?');
    if let Some(inner) = t.strip_suffix("[]") {
        return format!("{}[]", map_cs_type_to_lua(inner, _ns));
    }
    match t {
        "int" | "uint" | "long" | "ulong" | "short" | "ushort" | "byte" | "sbyte"
        | "System.Int32" | "System.Int64" | "System.UInt32" | "System.UInt64" => {
            "integer".to_string()
        }
        "float" | "double" | "decimal" | "System.Single" | "System.Double" => "number".to_string(),
        "bool" | "System.Boolean" => "boolean".to_string(),
        "string" | "char" | "System.String" => "string".to_string(),
        "object" | "System.Object" | "dynamic" | "LuaTable" => "any".to_string(),
        "LuaFunction" | "Action" | "System.Action" => "function".to_string(),
        "GameObject" => "CS.UnityEngine.GameObject".to_string(),
        "Transform" => "CS.UnityEngine.Transform".to_string(),
        "RectTransform" => "CS.UnityEngine.RectTransform".to_string(),
        "Component" => "CS.UnityEngine.Component".to_string(),
        "MonoBehaviour" => "CS.UnityEngine.MonoBehaviour".to_string(),
        "ScriptableObject" => "CS.UnityEngine.ScriptableObject".to_string(),
        "Vector2" => "CS.UnityEngine.Vector2".to_string(),
        "Vector3" => "CS.UnityEngine.Vector3".to_string(),
        "Quaternion" => "CS.UnityEngine.Quaternion".to_string(),
        "Color" => "CS.UnityEngine.Color".to_string(),
        "Sprite" => "CS.UnityEngine.Sprite".to_string(),
        "Texture" | "Texture2D" => format!("CS.UnityEngine.{}", t),
        _ if t.starts_with("List<") || t.starts_with("IList<") => {
            let inner = extract_between(t, "<", ">").unwrap_or("any");
            format!("{}[]", map_cs_type_to_lua(inner, _ns))
        }
        _ if t.starts_with("Dictionary<") || t.starts_with("IDictionary<") => {
            if let Some(inner) = extract_between(t, "<", ">")
                && let Some((k, v)) = inner.split_once(',')
            {
                return format!(
                    "table<{}, {}>",
                    map_cs_type_to_lua(k, _ns),
                    map_cs_type_to_lua(v, _ns)
                );
            }
            "table".to_string()
        }
        _ if t.starts_with("Action<") || t.starts_with("System.Action<") => "function".to_string(),
        _ if t.starts_with("Func<") || t.starts_with("System.Func<") => "function".to_string(),
        _ if t.contains('.') => format!("CS.{}", t.split('<').next().unwrap_or(t)),
        _ => "any".to_string(),
    }
}

fn resolve_cs_type_name(base: &str, current_ns: &str) -> String {
    match base {
        "MonoBehaviour" => "UnityEngine.MonoBehaviour".to_string(),
        "ScriptableObject" => "UnityEngine.ScriptableObject".to_string(),
        "Component" => "UnityEngine.Component".to_string(),
        "Object" => "UnityEngine.Object".to_string(),
        "Text" => "UnityEngine.UI.Text".to_string(),
        "Button" => "UnityEngine.UI.Button".to_string(),
        "Image" => "UnityEngine.UI.Image".to_string(),
        "RawImage" => "UnityEngine.UI.RawImage".to_string(),
        "Slider" => "UnityEngine.UI.Slider".to_string(),
        "Toggle" => "UnityEngine.UI.Toggle".to_string(),
        "ScrollRect" => "UnityEngine.UI.ScrollRect".to_string(),
        "InputField" => "UnityEngine.UI.InputField".to_string(),
        "TMP_Text" => "TMPro.TMP_Text".to_string(),
        "TextMeshProUGUI" => "TMPro.TextMeshProUGUI".to_string(),
        "TextMeshPro" => "TMPro.TextMeshPro".to_string(),
        _ if base.contains('.') => base.to_string(),
        _ if !current_ns.is_empty() => format!("{}.{}", current_ns, base),
        _ => base.to_string(),
    }
}

fn ensure_missing_unity_ui_types(
    types: &mut BTreeMap<String, CsTypeMeta>,
    referenced: &BTreeSet<String>,
    emit_core_fallback: bool,
) {
    let builtins: &[(&str, Option<&str>, &[(&str, &str)])] = &[
        ("UnityEngine.Object", None, &[("name", "string")]),
        ("UnityEngine.Component", Some("UnityEngine.Object"), &[("gameObject", "CS.UnityEngine.GameObject"), ("transform", "CS.UnityEngine.Transform"), ("tag", "string")]),
        ("UnityEngine.Transform", Some("UnityEngine.Component"), &[("position", "CS.UnityEngine.Vector3"), ("localPosition", "CS.UnityEngine.Vector3"), ("localScale", "CS.UnityEngine.Vector3"), ("parent", "CS.UnityEngine.Transform"), ("childCount", "integer")]),
        ("UnityEngine.RectTransform", Some("UnityEngine.Transform"), &[("anchoredPosition", "CS.UnityEngine.Vector2"), ("sizeDelta", "CS.UnityEngine.Vector2")]),
        ("UnityEngine.UI.Button", Some("UnityEngine.Component"), &[("interactable", "boolean"), ("onClick", "any")]),
        ("UnityEngine.UI.Text", Some("UnityEngine.Component"), &[("text", "string"), ("color", "CS.UnityEngine.Color")]),
        ("UnityEngine.UI.Image", Some("UnityEngine.Component"), &[("sprite", "any"), ("color", "CS.UnityEngine.Color"), ("fillAmount", "number")]),
        ("UnityEngine.Coroutine", None, &[]),
        ("UnityEngine.Canvas", Some("UnityEngine.Component"), &[("sortingOrder", "integer"), ("overrideSorting", "boolean")]),
        ("UnityEngine.CanvasGroup", Some("UnityEngine.Component"), &[("alpha", "number"), ("interactable", "boolean"), ("blocksRaycasts", "boolean")]),
        ("UnityEngine.Camera", Some("UnityEngine.Component"), &[("main", "CS.UnityEngine.Camera"), ("orthographicSize", "number")]),
        ("UnityEngine.Animator", Some("UnityEngine.Component"), &[("speed", "number"), ("enabled", "boolean")]),
        ("UnityEngine.AudioSource", Some("UnityEngine.Component"), &[("volume", "number"), ("isPlaying", "boolean"), ("loop", "boolean")]),
        ("UnityEngine.ParticleSystem", Some("UnityEngine.Component"), &[("isPlaying", "boolean")]),
        ("UnityEngine.SpriteRenderer", Some("UnityEngine.Component"), &[("sprite", "CS.UnityEngine.Sprite"), ("color", "CS.UnityEngine.Color"), ("sortingOrder", "integer")]),
        ("UnityEngine.BoxCollider2D", Some("UnityEngine.Component"), &[("size", "CS.UnityEngine.Vector2"), ("offset", "CS.UnityEngine.Vector2"), ("enabled", "boolean")]),
        ("UnityEngine.UI.Slider", Some("UnityEngine.Component"), &[("value", "number"), ("minValue", "number"), ("maxValue", "number"), ("wholeNumbers", "boolean"), ("interactable", "boolean"), ("onValueChanged", "any")]),
        ("UnityEngine.UI.Toggle", Some("UnityEngine.Component"), &[("isOn", "boolean"), ("interactable", "boolean"), ("onValueChanged", "any")]),
        ("UnityEngine.UI.ScrollRect", Some("UnityEngine.Component"), &[("content", "CS.UnityEngine.RectTransform"), ("viewport", "CS.UnityEngine.RectTransform"), ("horizontalNormalizedPosition", "number"), ("verticalNormalizedPosition", "number"), ("normalizedPosition", "CS.UnityEngine.Vector2"), ("onValueChanged", "any")]),
        ("UnityEngine.UI.RawImage", Some("UnityEngine.Component"), &[("texture", "CS.UnityEngine.Texture"), ("color", "CS.UnityEngine.Color")]),
        ("UnityEngine.UI.InputField", Some("UnityEngine.Component"), &[("text", "string"), ("interactable", "boolean"), ("onValueChanged", "any"), ("onEndEdit", "any")]),
        ("UnityEngine.UI.LayoutElement", Some("UnityEngine.Component"), &[("minWidth", "number"), ("minHeight", "number"), ("preferredWidth", "number"), ("preferredHeight", "number"), ("ignoreLayout", "boolean")]),
        ("TMPro.TMP_Text", Some("UnityEngine.Component"), &[("text", "string"), ("color", "CS.UnityEngine.Color"), ("fontSize", "number")]),
        ("TMPro.TextMeshProUGUI", Some("TMPro.TMP_Text"), &[("text", "string"), ("color", "CS.UnityEngine.Color"), ("fontSize", "number")]),
        ("TMPro.TextMeshPro", Some("TMPro.TMP_Text"), &[("text", "string"), ("color", "CS.UnityEngine.Color"), ("fontSize", "number")]),
        ("TMPro.TMP_InputField", Some("UnityEngine.Component"), &[("text", "string"), ("interactable", "boolean"), ("onValueChanged", "any"), ("onEndEdit", "any")]),
    ];

    for (full_name, base, fields) in builtins {
        if types.contains_key(*full_name) {
            continue;
        }
        // Avoid duplicating classes already emitted by `CORE_UNITY_FALLBACK_STUBS`
        if emit_core_fallback && CORE_UNITY_FALLBACK_TYPE_NAMES.contains(full_name) {
            continue;
        }
        // Only inject if referenced by Lua/Prefab OR part of core UI controls
        let is_core_ui = matches!(
            *full_name,
            "UnityEngine.Coroutine"
                | "UnityEngine.Canvas"
                | "UnityEngine.CanvasGroup"
                | "UnityEngine.UI.Slider"
                | "UnityEngine.UI.Toggle"
                | "UnityEngine.UI.ScrollRect"
                | "UnityEngine.UI.RawImage"
                | "UnityEngine.UI.InputField"
                | "TMPro.TextMeshProUGUI"
                | "TMPro.TextMeshPro"
        );
        if !is_core_ui && !referenced.contains(*full_name) {
            continue;
        }
        let mut meta = CsTypeMeta {
            full_name: (*full_name).to_string(),
            base_type: base.map(str::to_string),
            is_xlua_wrapped: true,
            ..Default::default()
        };
        for (fname, fty) in *fields {
            meta.fields.insert((*fname).to_string(), (*fty).to_string());
        }
        types.insert((*full_name).to_string(), meta);
    }
}

fn render_unity_xlua_meta(
    types: &BTreeMap<String, &CsTypeMeta>,
    cs_globals: &CsLuaGlobalCollector,
    known_lua_classes: &BTreeSet<String>,
    emit_core_fallback: bool,
) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated by emmy_luals (Offline .NET DLL + C# Source + xLua Scanner).\n");
    out.push_str("-- Supports CS.* completion, C#-injected Lua globals, type checking, and direct Go-To-Definition to .cs files.\n\n");

    out.push_str("---@class CS\nCS = {}\n\n");
    out.push_str("---@param csType any\n---@return CS.System.Type\nfunction typeof(csType) end\n\n");
    out.push_str("---@class CS.System.Type\n---@field Name string\n---@field FullName string\n\n");
    out.push_str("---@class CS.System.Collections.IEnumerator\n\n");
    out.push_str(XLUA_BUILTIN_GLOBAL_STUB);
    out.push('\n');

    // Emit C#-injected Lua globals (e.g. `_luaEnv.Global.Set("HAS_LUA_SPLIT_BUNDLE", true)`,
    // `Lua.xlua_setglobal(L, "import")`, `AddBuildin("cjson", ...)`, `DeviceABTest.SyncToLua(...)`)
    if !cs_globals.globals.is_empty()
        || !cs_globals.dotted_globals.is_empty()
        || !cs_globals.add_buildins.is_empty()
    {
        out.push_str("-- ============================================================\n");
        out.push_str("-- C# Host-Injected Lua Globals\n");
        out.push_str("-- ============================================================\n\n");

        for g in cs_globals.globals.values() {
            out.push_str(&g.source_loc.format_marker());
            out.push('\n');
            if let Some(doc) = &g.doc {
                emit_lua_doc_lines_capped(&mut out, doc, 3);
            }
            if g.lua_type == "fun(...: any): any" {
                out.push_str("---@param ... any\n---@return any\n");
                out.push_str(&format!("function {}(...) end\n\n", g.name));
            } else {
                out.push_str(&format!("---@type {}\n{} = nil\n\n", g.lua_type, g.name));
            }
        }

        // Dotted `SetInPath("Foo.Bar", val)` globals
        let mut declared_dotted_roots: BTreeSet<String> = BTreeSet::new();
        for g in cs_globals.dotted_globals.values() {
            let parts: Vec<&str> = g.name.split('.').collect();
            let mut acc = String::new();
            for part in &parts[..parts.len() - 1] {
                if !acc.is_empty() {
                    acc.push('.');
                }
                acc.push_str(part);
                if !cs_globals.globals.contains_key(&acc) && !declared_dotted_roots.contains(&acc) {
                    out.push_str(&format!("{} = {{}}\n", acc));
                    declared_dotted_roots.insert(acc.clone());
                }
            }
            out.push_str(&g.source_loc.format_marker());
            out.push('\n');
            if let Some(doc) = &g.doc {
                emit_lua_doc_lines_capped(&mut out, doc, 3);
            }
            out.push_str(&format!("---@type {}\n{} = nil\n\n", g.lua_type, g.name));
        }

        // xLua `AddBuildin("cjson", ...)` built-in C modules used as globals
        for (bname, bloc) in &cs_globals.add_buildins {
            if cs_globals.globals.contains_key(bname) {
                continue;
            }
            out.push_str(&bloc.format_marker());
            out.push('\n');
            if bname == "cjson" {
                out.push_str(CJSON_BUILTIN_STUB);
                out.push('\n');
            } else {
                out.push_str(&format!(
                    "--- Built-in Lua C module registered via C# `AddBuildin(\"{}\", ...)`.\n---@type any\n{} = nil\n\n",
                    bname, bname
                ));
            }
        }
    }

    if emit_core_fallback {
        out.push_str(CORE_UNITY_FALLBACK_STUBS);
        out.push('\n');
    }

    let mut declared_tables: BTreeSet<String> = BTreeSet::new();
    declared_tables.insert("CS".to_string());
    if emit_core_fallback {
        declared_tables.insert("CS.UnityEngine".to_string());
        declared_tables.insert("CS.UnityEngine.UI".to_string());
        declared_tables.insert("CS.TMPro".to_string());
    }

    // Emit pure namespace tables first — skip any prefix that is itself an emitted C# class
    // (such as an outer class with nested types like `Engine.Modules.LuaModule`), so each C# class
    // table is declared strictly ONCE and never collides with a plain `{}` table!
    let mut pure_namespaces = BTreeSet::new();
    for full_name in types.keys() {
        let parts: Vec<&str> = full_name.split('.').collect();
        if parts.len() > 1 {
            let mut raw_acc = String::new();
            for part in &parts[..parts.len() - 1] {
                if !raw_acc.is_empty() {
                    raw_acc.push('.');
                }
                raw_acc.push_str(part);
                if types.contains_key(&raw_acc) {
                    break;
                }
                let cs_ns = format!("CS.{}", raw_acc);
                if !declared_tables.contains(&cs_ns) {
                    pure_namespaces.insert(cs_ns);
                }
            }
        }
    }

    for ns in &pure_namespaces {
        out.push_str(&format!("{} = {{}}\n", ns));
        declared_tables.insert(ns.clone());
    }
    if !pure_namespaces.is_empty() {
        out.push('\n');
    }

    for meta in types.values() {
        let cs_class = format!("CS.{}", meta.full_name);

        // Lazily ensure any intermediate prefix beneath an emitted outer class exists first
        let parts: Vec<&str> = meta.full_name.split('.').collect();
        if parts.len() > 1 {
            let mut cs_acc = String::from("CS");
            for part in &parts[..parts.len() - 1] {
                cs_acc.push('.');
                cs_acc.push_str(part);
                if !declared_tables.contains(&cs_acc) {
                    out.push_str(&format!("{} = {{}}\n", cs_acc));
                    declared_tables.insert(cs_acc.clone());
                }
            }
        }

        if let Some(loc) = &meta.source_loc {
            out.push_str(&loc.format_marker());
            out.push('\n');
        }
        if let Some(doc) = &meta.doc {
            emit_lua_doc_lines(&mut out, doc);
        }
        if let Some(base) = &meta.base_type {
            out.push_str(&format!("---@class {} : CS.{}\n", cs_class, base));
        } else {
            out.push_str(&format!("---@class {}\n", cs_class));
        }
        for (fname, fty) in &meta.fields {
            if let Some(floc) = meta.field_locs.get(fname) {
                out.push_str(&floc.format_marker());
                out.push('\n');
            }
            if let Some(fdoc) = meta.field_docs.get(fname) {
                let one_line = fdoc.replace('\n', " ");
                out.push_str(&format!("---@field {} {} {}\n", fname, fty, one_line));
            } else {
                out.push_str(&format!("---@field {} {}\n", fname, fty));
            }
        }
        for (fname, fty) in &meta.static_fields {
            if let Some(floc) = meta.field_locs.get(fname) {
                out.push_str(&floc.format_marker());
                out.push('\n');
            }
            if let Some(fdoc) = meta.field_docs.get(fname) {
                let one_line = fdoc.replace('\n', " ");
                out.push_str(&format!("---@field {} {} {}\n", fname, fty, one_line));
            } else {
                out.push_str(&format!("---@field {} {}\n", fname, fty));
            }
        }
        for ctor in &meta.constructors {
            let pstr: Vec<String> = ctor
                .params
                .iter()
                .map(|(n, ty)| format!("{}: {}", n, ty))
                .collect();
            out.push_str(&format!(
                "---@overload fun({}): {}\n",
                pstr.join(", "),
                cs_class
            ));
        }
        out.push_str(&format!("{} = {{}}\n", cs_class));
        declared_tables.insert(cs_class.clone());

        emit_cs_methods(
            &mut out,
            &cs_class,
            false,
            &meta.methods,
            &meta.method_locs,
            &meta.method_docs,
        );
        emit_cs_methods(
            &mut out,
            &cs_class,
            true,
            &meta.static_methods,
            &meta.method_locs,
            &meta.method_docs,
        );
        out.push('\n');
    }

    // Emit `CS.`-free doc aliases (`---@alias UnityEngine.RectTransform CS.UnityEngine.RectTransform`)
    // so existing EmmyLua annotations (`---@field x UnityEngine.RectTransform`, `---@type Engine.Lib.AppVersion`,
    // `---@field TxtState CustomText`) resolve cleanly with ZERO `undefined-doc-name` yellow squigglies!
    let mut alias_names: BTreeSet<String> = types.keys().cloned().collect();
    if emit_core_fallback {
        for core_ty in CORE_UNITY_FALLBACK_TYPE_NAMES {
            alias_names.insert((*core_ty).to_string());
        }
    }
    alias_names.insert("System.Type".to_string());
    alias_names.insert("System.Collections.IEnumerator".to_string());

    let mut emitted_aliases = false;
    for full_name in &alias_names {
        let is_single_segment = !full_name.contains('.');
        if is_single_segment
            && (known_lua_classes.contains(full_name)
                || is_lua_builtin_or_reserved_global(full_name)
                || is_lua_keyword(full_name)
                || is_lua_primitive_type_name(full_name))
        {
            continue;
        }
        if !emitted_aliases {
            out.push_str("-- ============================================================\n");
            out.push_str("-- Non-CS Doc Type Aliases (for ---@type / ---@field UnityEngine.*)\n");
            out.push_str("-- ============================================================\n");
            emitted_aliases = true;
        }
        out.push_str(&format!("---@alias {} CS.{}\n", full_name, full_name));
    }
    if emitted_aliases {
        out.push('\n');
    }

    out
}

fn emit_lua_doc_lines_capped(out: &mut String, doc: &str, max_lines: usize) {
    let mut emitted = 0usize;
    for line in doc.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            out.push_str("--- ");
            out.push_str(trimmed);
            out.push('\n');
            emitted += 1;
            if emitted >= max_lines {
                break;
            }
        }
    }
}

fn emit_lua_doc_lines(out: &mut String, doc: &str) {
    for line in doc.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            out.push_str("--- ");
            out.push_str(trimmed);
            out.push('\n');
        }
    }
}

fn emit_cs_methods(
    out: &mut String,
    cs_class: &str,
    is_static: bool,
    methods: &BTreeMap<String, Vec<CsMethodOverload>>,
    method_locs: &BTreeMap<String, SourceLocation>,
    method_docs: &BTreeMap<String, CsDocComment>,
) {
    let sep = if is_static { "." } else { ":" };
    for (mname, overloads) in methods {
        if is_lua_keyword(mname) {
            continue;
        }
        let Some(primary) = overloads.first() else {
            continue;
        };
        if let Some(loc) = method_locs.get(mname) {
            out.push_str(&loc.format_marker());
            out.push('\n');
        }
        let doc = method_docs.get(mname);
        if let Some(summary) = doc.and_then(|d| d.summary.as_deref()) {
            emit_lua_doc_lines(out, summary);
        }
        for extra in overloads.iter().skip(1) {
            let mut sig_parts = Vec::new();
            if !is_static {
                sig_parts.push(format!("self: {}", cs_class));
            }
            for (pname, pty) in &extra.params {
                if pname == "..." {
                    sig_parts.push(format!("...: {}", pty));
                } else {
                    sig_parts.push(format!("{}: {}", pname, pty));
                }
            }
            if let Some(ret) = &extra.return_type {
                out.push_str(&format!(
                    "---@overload fun({}): {}\n",
                    sig_parts.join(", "),
                    ret
                ));
            } else {
                out.push_str(&format!("---@overload fun({})\n", sig_parts.join(", ")));
            }
        }
        for (pname, pty) in &primary.params {
            if pname == "..." {
                out.push_str(&format!("---@vararg {}\n", pty));
            } else {
                let raw_name = pname.trim_end_matches('?');
                if let Some(pdoc) = doc.and_then(|d| d.params.get(raw_name)) {
                    let one_line = pdoc.replace('\n', " ");
                    out.push_str(&format!("---@param {} {} {}\n", pname, pty, one_line));
                } else {
                    out.push_str(&format!("---@param {} {}\n", pname, pty));
                }
            }
        }
        if let Some(ret) = &primary.return_type {
            if let Some(rdoc) = doc.and_then(|d| d.returns.as_deref()) {
                let one_line = rdoc.replace('\n', " ");
                out.push_str(&format!("---@return {} {}\n", ret, one_line));
            } else {
                out.push_str(&format!("---@return {}\n", ret));
            }
        }
        let arg_names: Vec<String> = primary
            .params
            .iter()
            .map(|(n, _)| n.trim_end_matches('?').to_string())
            .collect();
        out.push_str(&format!(
            "function {}{}{}({}) end\n",
            cs_class,
            sep,
            mname,
            arg_names.join(", ")
        ));
    }
}

fn extract_between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let s = text.find(start)? + start.len();
    let e = text[s..].find(end)?;
    Some(&text[s..s + e])
}

fn extract_quoted_string_in_register_func(line: &str) -> Option<String> {
    let first_quote = line.find('"')?;
    let rest = &line[first_quote + 1..];
    let end_quote = rest.find('"')?;
    Some(rest[..end_quote].to_string())
}

fn split_cs_code_and_comment(raw_line: &str) -> (&str, Option<&str>) {
    let bytes = raw_line.as_bytes();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if in_sq {
            if b == b'\\' {
                escaped = true;
            } else if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_dq = true;
        } else if b == b'\'' {
            in_sq = true;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            let comment = raw_line[i + 2..].trim();
            let comment_opt = if comment.is_empty() {
                None
            } else {
                Some(comment)
            };
            return (&raw_line[..i], comment_opt);
        }
        i += 1;
    }
    (raw_line, None)
}

fn parse_cs_string_const(line: &str) -> Option<(String, String)> {
    let eq = line.find('=')?;
    let lhs = line[..eq].trim();
    let rhs = line[eq + 1..].trim().trim_end_matches(';').trim();
    let ident = lhs.split_whitespace().last()?.trim();
    if !is_valid_ident(ident) {
        return None;
    }
    let val = parse_cs_string_literal(rhs)?;
    if val.is_empty() {
        return None;
    }
    Some((ident.to_string(), val))
}

fn parse_cs_string_literal(expr: &str) -> Option<String> {
    let s = expr.trim();
    let s = s.strip_prefix('@').unwrap_or(s);
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        if !inner.contains('"') {
            return Some(inner.to_string());
        }
    }
    None
}

fn parse_any_cs_method_header(line: &str, ns: &str) -> Option<(String, Vec<(String, String)>)> {
    if line.contains(" class ")
        || line.contains(" struct ")
        || line.contains(" enum ")
        || line.contains(" interface ")
        || line.contains(" delegate ")
        || line.starts_with("if ")
        || line.starts_with("if(")
        || line.starts_with("for ")
        || line.starts_with("for(")
        || line.starts_with("foreach ")
        || line.starts_with("foreach(")
        || line.starts_with("while ")
        || line.starts_with("while(")
        || line.starts_with("switch ")
        || line.starts_with("switch(")
        || line.starts_with("catch")
        || line.starts_with("using ")
        || line.starts_with("using(")
        || line.starts_with("return ")
        || line.ends_with(';')
    {
        return None;
    }
    let lparen = line.find('(')?;
    let rparen = line[lparen + 1..].find(')')?;
    let before = line[..lparen].trim();
    let params_str = &line[lparen + 1..lparen + 1 + rparen];
    let mut split = before.rsplitn(2, char::is_whitespace);
    let raw_name = split.next()?.trim();
    let before_name = split.next()?.trim();
    if before_name.is_empty() {
        return None;
    }
    let method_name = raw_name.split('<').next().unwrap_or(raw_name).trim();
    if !is_valid_ident(method_name) {
        return None;
    }
    let params = parse_cs_params(params_str, ns);
    Some((method_name.to_string(), params))
}

fn is_lua_builtin_or_reserved_global(name: &str) -> bool {
    matches!(
        name,
        "_G" | "_VERSION"
            | "_ENV"
            | "assert"
            | "collectgarbage"
            | "dofile"
            | "error"
            | "getmetatable"
            | "ipairs"
            | "load"
            | "loadfile"
            | "loadstring"
            | "next"
            | "pairs"
            | "pcall"
            | "print"
            | "rawequal"
            | "rawget"
            | "rawlen"
            | "rawset"
            | "require"
            | "select"
            | "setmetatable"
            | "tonumber"
            | "tostring"
            | "type"
            | "warn"
            | "xpcall"
            | "unpack"
            | "setfenv"
            | "getfenv"
            | "module"
            | "coroutine"
            | "debug"
            | "io"
            | "math"
            | "os"
            | "package"
            | "string"
            | "table"
            | "utf8"
            | "bit32"
            | "CS"
            | "typeof"
            | "xlua"
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_cs_lua_globals_from_line(
    line: &str,
    all_lines: &[&str],
    line_idx: usize,
    rel_path: &str,
    line_no: usize,
    stmt_doc: Option<&str>,
    current_type_short: Option<&str>,
    active_method: Option<(&str, &[(String, String)])>,
    collector: &mut CsLuaGlobalCollector,
) {
    // Skip extern P/Invoke or method declarations of the C-API / helper signatures themselves
    let is_decl_line = line.contains(" extern ")
        || line.contains("void AddBuildin(")
        || line.contains("int xlua_setglobal(")
        || line.contains("void lua_setglobal(")
        || line.contains("void SetGlobal(")
        || line.contains("void SetInPath<")
        || line.contains("void Set<");
    if is_decl_line {
        return;
    }

    // 1. xLua `.Global.Set(...)` / `.Global.Set<K, V>(...)` and `.Global.SetInPath(...)`
    for (pat, is_path_mode) in [(".Global.Set", false), (".Global.SetInPath", true)] {
        let mut search_from = 0usize;
        while let Some(rel_pos) = line[search_from..].find(pat) {
            let pos = search_from + rel_pos;
            let after = &line[pos + pat.len()..];
            search_from = pos + pat.len();

            // Skip `.Global.SetInPath` when matching `.Global.Set`
            if !is_path_mode && after.starts_with("InPath") {
                continue;
            }
            let (generic_val_ty, args_slice) = match parse_optional_generic_and_call_args(after) {
                Some(v) => v,
                None => continue,
            };
            let args = split_top_level_args(args_slice);
            if args.len() < 2 {
                continue;
            }
            let key_arg = args[0].trim();
            let val_arg = args[1].trim();
            let mut lua_ty = infer_lua_type_from_cs_expr(val_arg);
            if lua_ty == "any"
                && let Some(gty) = generic_val_ty
            {
                lua_ty = gty;
            }
            let loc = SourceLocation::new(rel_path, line_no, "cs_global");

            if let Some(key_lit) = parse_cs_string_literal(key_arg) {
                if is_path_mode || key_lit.contains('.') {
                    collector.insert_dotted_global(
                        key_lit,
                        lua_ty,
                        stmt_doc.map(str::to_string),
                        loc,
                    );
                } else {
                    collector.insert_global(CsLuaGlobal {
                        name: key_lit,
                        lua_type: lua_ty,
                        doc: stmt_doc.map(str::to_string),
                        source_loc: loc,
                    });
                }
            } else if let Some((mname, mparams)) = active_method
                && let Some(cls_short) = current_type_short
                && let Some(key_idx) = mparams
                    .iter()
                    .position(|(pn, _)| pn.trim_end_matches('?') == key_arg)
            {
                // Discovered a reusable C# wrapper helper (e.g. `DeviceABTest.SyncToLua(key, val)`)!
                let val_param_idx = mparams
                    .iter()
                    .position(|(pn, _)| pn.trim_end_matches('?') == val_arg);
                let default_lua_type = val_param_idx
                    .and_then(|idx| mparams.get(idx))
                    .map(|(_, ty)| ty.clone())
                    .unwrap_or_else(|| lua_ty.clone());
                let already = collector.wrappers.iter().any(|w| {
                    w.class_short == cls_short && w.method_name == mname && w.key_param_idx == key_idx
                });
                if !already {
                    collector.wrappers.push(CsGlobalWrapperMethod {
                        class_short: cls_short.to_string(),
                        method_name: mname.to_string(),
                        key_param_idx: key_idx,
                        val_param_idx,
                        default_lua_type,
                    });
                }
            } else if looks_like_cs_const_ref(key_arg) {
                collector.deferred_const_sets.push(DeferredConstGlobalSet {
                    const_expr: key_arg.to_string(),
                    enclosing_class: current_type_short.map(str::to_string),
                    lua_type: lua_ty,
                    doc: stmt_doc.map(str::to_string),
                    source_loc: loc,
                });
            }
        }
    }

    // 2. Lua / xLua C-API `xlua_setglobal(L, "NAME")`, `lua_setglobal(L, "NAME")`, `lua_register(L, "NAME", fn)`
    for (pat, is_register) in [
        ("xlua_setglobal(", false),
        ("lua_setglobal(", false),
        ("lua_register(", true),
    ] {
        if let Some(pos) = line.find(pat) {
            let after_open = &line[pos + pat.len() - 1..];
            if let Some((_, args_slice)) = parse_optional_generic_and_call_args(after_open) {
                let args = split_top_level_args(args_slice);
                if args.len() >= 2
                    && let Some(key_lit) = parse_cs_string_literal(args[1].trim())
                {
                    let lua_ty = if is_register {
                        "fun(...: any): any".to_string()
                    } else {
                        infer_lua_type_from_preceding_capi_pushes(all_lines, line_idx)
                    };
                    collector.insert_global(CsLuaGlobal {
                        name: key_lit,
                        lua_type: lua_ty,
                        doc: stmt_doc.map(str::to_string),
                        source_loc: SourceLocation::new(rel_path, line_no, "cs_global"),
                    });
                }
            }
        }
    }

    // 3. Generic Lua host `.SetGlobal("NAME", expr)` (ToLua / SLua / MoonSharp / custom bridge)
    if let Some(pos) = line.find(".SetGlobal(") {
        let prefix_lower = line[..pos].to_ascii_lowercase();
        let is_lua_recv = (prefix_lower.contains("lua")
            || prefix_lower.contains("script")
            || prefix_lower.contains("global")
            || prefix_lower.contains("vm"))
            && !prefix_lower.contains("shader")
            && !prefix_lower.contains("commandbuffer")
            && !prefix_lower.contains("material")
            && !prefix_lower.contains("animator");
        if is_lua_recv
            && let Some((_, args_slice)) =
                parse_optional_generic_and_call_args(&line[pos + ".SetGlobal".len()..])
        {
            let args = split_top_level_args(args_slice);
            if args.len() >= 2 {
                let key_arg = args[0].trim();
                let val_arg = args[1].trim();
                let lua_ty = infer_lua_type_from_cs_expr(val_arg);
                let loc = SourceLocation::new(rel_path, line_no, "cs_global");
                if let Some(key_lit) = parse_cs_string_literal(key_arg) {
                    collector.insert_global(CsLuaGlobal {
                        name: key_lit,
                        lua_type: lua_ty,
                        doc: stmt_doc.map(str::to_string),
                        source_loc: loc,
                    });
                } else if looks_like_cs_const_ref(key_arg) {
                    collector.deferred_const_sets.push(DeferredConstGlobalSet {
                        const_expr: key_arg.to_string(),
                        enclosing_class: current_type_short.map(str::to_string),
                        lua_type: lua_ty,
                        doc: stmt_doc.map(str::to_string),
                        source_loc: loc,
                    });
                }
            }
        }
    }

    // 4. Indexer assignment `.Global["NAME"] = expr` or `luaState["NAME"] = expr`
    if let Some(bracket_pos) = line.find("[\"")
        && let Some(rel_close) = line[bracket_pos + 2..].find("\"]")
    {
        let prefix = line[..bracket_pos].trim();
        let after_bracket = line[bracket_pos + 2 + rel_close + 2..].trim();
        let is_assign = after_bracket.starts_with('=') && !after_bracket.starts_with("==");
        let prefix_lower = prefix.to_ascii_lowercase();
        let is_lua_global_recv = prefix.ends_with(".Global")
            || prefix == "Global"
            || prefix_lower.ends_with("luastate")
            || prefix_lower.ends_with("luaenv")
            || prefix_lower.ends_with("lua_env")
            || prefix_lower.ends_with("lua_state")
            || prefix_lower.ends_with(".globals");
        if is_assign && is_lua_global_recv {
            let key_lit = &line[bracket_pos + 2..bracket_pos + 2 + rel_close];
            let rhs = after_bracket[1..].trim().trim_end_matches(';').trim();
            if is_valid_ident(key_lit) {
                collector.insert_global(CsLuaGlobal {
                    name: key_lit.to_string(),
                    lua_type: infer_lua_type_from_cs_expr(rhs),
                    doc: stmt_doc.map(str::to_string),
                    source_loc: SourceLocation::new(rel_path, line_no, "cs_global"),
                });
            }
        }
    }

    // 5. xLua `AddBuildin("cjson", Lua.LoadCJson)` built-in C modules
    if let Some(pos) = line.find("AddBuildin(") {
        let after_open = &line[pos + "AddBuildin".len()..];
        if let Some((_, args_slice)) = parse_optional_generic_and_call_args(after_open) {
            let args = split_top_level_args(args_slice);
            if let Some(first) = args.first()
                && let Some(mod_name) = parse_cs_string_literal(first.trim())
                && is_valid_ident(&mod_name)
                && !is_lua_builtin_or_reserved_global(&mod_name)
                && mod_name != "socket"
            {
                collector
                    .add_buildins
                    .entry(mod_name)
                    .or_insert_with(|| SourceLocation::new(rel_path, line_no, "cs_global"));
            }
        }
    }

    // 6. C# -> Lua callback/lifecycle bindings:
    //    `mluaTable.Get<LuaFunction>("OnInitialize")`,
    //    `luaTable.Get<Action<int>>("OnShow")`,
    //    `luaTable.GetInPath<LuaFunction>("OnBackShow")`,
    //    `LuaModule.GetLuaFunction(table, "Awake")`,
    //    `CallLuaFunction("OnFinalize")`
    extract_cs_lua_callbacks_from_line(line, rel_path, line_no, current_type_short, collector);
}

fn is_generic_non_callback_method(name: &str) -> bool {
    matches!(
        name,
        "New"
            | "new"
            | "ctor"
            | "Bind"
            | "Get"
            | "Set"
            | "ToString"
            | "Dispose"
            | "Init"
            | "Start"
            | "Update"
            | "Destroy"
            | "Open"
            | "Close"
            | "Show"
            | "Hide"
            | "Reset"
            | "Clear"
    ) || name.starts_with("__")
}

fn is_lua_delegate_generic_arg(raw: &str) -> bool {
    let t = raw.trim();
    t == "LuaFunction"
        || t.ends_with(".LuaFunction")
        || t == "Action"
        || t.starts_with("Action<")
        || t.starts_with("System.Action")
        || t == "Func"
        || t.starts_with("Func<")
        || t.starts_with("System.Func")
        || t.contains("LuaAction")
        || t.contains("LuaDelegate")
}

fn extract_cs_lua_callbacks_from_line(
    line: &str,
    rel_path: &str,
    line_no: usize,
    current_type_short: Option<&str>,
    collector: &mut CsLuaGlobalCollector,
) {
    let record = |collector: &mut CsLuaGlobalCollector, raw_name: &str| {
        let method_name = raw_name.rsplit('.').next().unwrap_or(raw_name).trim();
        if !is_valid_ident(method_name)
            || method_name.len() < 3
            || is_generic_non_callback_method(method_name)
            || is_lua_builtin_or_reserved_global(method_name)
        {
            return;
        }
        let snippet = if line.len() > 120 {
            format!("{}...", &line[..117])
        } else {
            line.to_string()
        };
        let site = CsCallbackSite {
            file: rel_path.to_string(),
            line: line_no,
            cs_class: current_type_short.map(str::to_string),
            snippet,
        };
        let entry = collector.callbacks.entry(method_name.to_string()).or_default();
        if !entry.iter().any(|e| e.file == site.file && e.line == site.line) && entry.len() < 16 {
            entry.push(site);
        }
    };

    // Pattern A: `.Get<LuaFunction>("OnInitialize")` / `.GetInPath<Action<...>>("OnShow")`
    for pat in [".Get<", ".GetInPath<"] {
        let mut search_from = 0usize;
        while let Some(rel_pos) = line[search_from..].find(pat) {
            let pos = search_from + rel_pos;
            let after_pat = &line[pos + pat.len()..];
            search_from = pos + pat.len();

            // Find matching `>` respecting nested generics like `Action<int, string>`
            let mut depth = 1i32;
            let mut gt_idx = None;
            for (i, ch) in after_pat.char_indices() {
                match ch {
                    '<' => depth += 1,
                    '>' => {
                        depth -= 1;
                        if depth == 0 {
                            gt_idx = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(gt) = gt_idx else { continue };
            let generic_arg = after_pat[..gt].trim();
            if !is_lua_delegate_generic_arg(generic_arg) {
                continue;
            }
            let after_gt = after_pat[gt + 1..].trim_start();
            if let Some((_, args_slice)) = parse_optional_generic_and_call_args(after_gt) {
                let args = split_top_level_args(args_slice);
                if let Some(first) = args.first()
                    && let Some(lit) = parse_cs_string_literal(first.trim())
                {
                    record(collector, &lit);
                }
            }
        }
    }

    // Pattern B: `GetLuaFunction(table, "Awake")` / `CallLuaFunction("OnFinalize")` / `CallLua("OnPause")`
    for pat in ["GetLuaFunction(", "CallLuaFunction(", "CallLua("] {
        let mut search_from = 0usize;
        while let Some(rel_pos) = line[search_from..].find(pat) {
            let pos = search_from + rel_pos;
            let after_name = &line[pos + pat.len() - 1..];
            search_from = pos + pat.len();
            if let Some((_, args_slice)) = parse_optional_generic_and_call_args(after_name) {
                let args = split_top_level_args(args_slice);
                for arg in &args {
                    if let Some(lit) = parse_cs_string_literal(arg.trim()) {
                        record(collector, &lit);
                        break;
                    }
                }
            }
        }
    }
}

fn resolve_wrapper_global_calls(
    cs_source_paths: &[(std::path::PathBuf, String)],
    collector: &mut CsLuaGlobalCollector,
) {
    let wrappers = collector.wrappers.clone();
    for (path, rel_path) in cs_source_paths {
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        if !wrappers.iter().any(|w| content.contains(&w.method_name)) {
            continue;
        }
        let mut current_class_short: Option<String> = None;
        for (line_idx, raw_line) in content.lines().enumerate() {
            let (code_part, trailing_comment) = split_cs_code_and_comment(raw_line);
            let line = code_part.trim();
            if line.is_empty() {
                continue;
            }
            if let Some((_, name, _)) = parse_type_decl(line) {
                current_class_short = Some(name);
            }
            for w in &wrappers {
                let needle = format!("{}(", w.method_name);
                let Some(pos) = line.find(&needle) else {
                    continue;
                };
                // Skip the wrapper method's own definition header
                if line[..pos].contains(" void ")
                    || line[..pos].contains(" bool ")
                    || line[..pos].contains(" static ")
                {
                    continue;
                }
                let after = &line[pos + w.method_name.len()..];
                let Some((_, args_slice)) = parse_optional_generic_and_call_args(after) else {
                    continue;
                };
                let args = split_top_level_args(args_slice);
                let Some(raw_key) = args.get(w.key_param_idx) else {
                    continue;
                };
                let key_arg = raw_key.trim();
                let resolved = if let Some(lit) = parse_cs_string_literal(key_arg) {
                    Some((lit, None))
                } else {
                    collector.resolve_string_const(key_arg, current_class_short.as_deref())
                };
                let Some((global_name, const_doc)) = resolved else {
                    continue;
                };
                let val_ty = w
                    .val_param_idx
                    .and_then(|idx| args.get(idx))
                    .map(|expr| infer_lua_type_from_cs_expr(expr.trim()))
                    .filter(|ty| ty != "any")
                    .unwrap_or_else(|| w.default_lua_type.clone());
                let doc = trailing_comment
                    .map(str::to_string)
                    .or(const_doc);
                collector.insert_global(CsLuaGlobal {
                    name: global_name,
                    lua_type: val_ty,
                    doc,
                    source_loc: SourceLocation::new(rel_path, line_idx + 1, "cs_global"),
                });
            }
        }
    }
}

fn parse_optional_generic_and_call_args(after_name: &str) -> Option<(Option<String>, &str)> {
    let mut s = after_name;
    let mut generic_val_type = None;
    if s.starts_with('<') {
        let mut depth = 0i32;
        let mut end_idx = None;
        for (i, ch) in s.char_indices() {
            match ch {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        end_idx = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let close = end_idx?;
        let gen_inner = &s[1..close];
        let gen_parts = split_top_level_args(gen_inner);
        if let Some(last_ty) = gen_parts.last() {
            let mapped = map_cs_type_to_lua(last_ty.trim(), "");
            if mapped != "any" {
                generic_val_type = Some(mapped);
            }
        }
        s = s[close + 1..].trim_start();
    }
    if !s.starts_with('(') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_dq {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_dq = false;
            }
            continue;
        }
        if in_sq {
            if b == b'\\' {
                escaped = true;
            } else if b == b'\'' {
                in_sq = false;
            }
            continue;
        }
        match b {
            b'"' => in_dq = true,
            b'\'' => in_sq = true,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((generic_val_type, &s[1..i]));
                }
            }
            _ => {}
        }
    }
    None
}

fn split_top_level_args(args: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = args.as_bytes();
    let mut start = 0usize;
    let mut paren = 0i32;
    let mut angle = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_dq {
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_dq = false;
            }
            continue;
        }
        if in_sq {
            if b == b'\\' {
                escaped = true;
            } else if b == b'\'' {
                in_sq = false;
            }
            continue;
        }
        match b {
            b'"' => in_dq = true,
            b'\'' => in_sq = true,
            b'(' => paren += 1,
            b')' => paren -= 1,
            b'<' => angle += 1,
            b'>' => angle -= 1,
            b'[' => bracket += 1,
            b']' => bracket -= 1,
            b'{' => brace += 1,
            b'}' => brace -= 1,
            b',' if paren == 0 && angle == 0 && bracket == 0 && brace == 0 => {
                out.push(args[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = args[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn looks_like_cs_const_ref(expr: &str) -> bool {
    let s = expr.trim();
    !s.is_empty()
        && !s.contains('(')
        && !s.contains(' ')
        && s.split('.').all(is_valid_ident)
}

fn infer_lua_type_from_cs_expr(expr: &str) -> String {
    let s = expr.trim();
    if s.is_empty() {
        return "any".to_string();
    }
    if s == "true" || s == "false" {
        return "boolean".to_string();
    }
    if s.starts_with('"')
        || s.starts_with("@\"")
        || s.starts_with("$\"")
        || s == "string.Empty"
    {
        return "string".to_string();
    }
    if s.starts_with("new Func<")
        || s.starts_with("new System.Func<")
        || s.starts_with("new Action")
        || s.starts_with("new System.Action")
        || s.contains("=>")
        || s.starts_with("delegate")
    {
        return "fun(...: any): any".to_string();
    }
    // Numeric literals (`42`, `-1`, `0x10`, `1.5f`, `3.14`)
    let num = s.trim_start_matches(['-', '+']);
    if !num.is_empty() && num.as_bytes()[0].is_ascii_digit() {
        let trimmed_suf = num.trim_end_matches(['f', 'F', 'd', 'D', 'm', 'M', 'l', 'L', 'u', 'U']);
        if trimmed_suf.starts_with("0x") || trimmed_suf.starts_with("0X") {
            return "integer".to_string();
        }
        if trimmed_suf.contains('.') || num.ends_with(['f', 'F', 'd', 'D', 'm', 'M']) {
            return "number".to_string();
        }
        if trimmed_suf.chars().all(|c| c.is_ascii_digit() || c == '_') {
            return "integer".to_string();
        }
    }
    "any".to_string()
}

fn infer_lua_type_from_preceding_capi_pushes(all_lines: &[&str], line_idx: usize) -> String {
    let start = line_idx.saturating_sub(3);
    for raw in all_lines[start..line_idx].iter().rev() {
        let lower = raw.to_ascii_lowercase();
        if lower.contains("pushstdcallcfunction")
            || lower.contains("pushcfunction")
            || lower.contains("pushcclosure")
        {
            return "fun(...: any): any".to_string();
        }
        if lower.contains("pushboolean") {
            return "boolean".to_string();
        }
        if lower.contains("pushinteger") || lower.contains("pushint64") {
            return "integer".to_string();
        }
        if lower.contains("pushnumber") {
            return "number".to_string();
        }
        if lower.contains("pushstring") {
            return "string".to_string();
        }
        if lower.contains("newtable") || lower.contains("createtable") {
            return "table".to_string();
        }
    }
    "any".to_string()
}

pub fn is_valid_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_lua_keyword(s: &str) -> bool {
    matches!(
        s,
        "and"
            | "break"
            | "do"
            | "else"
            | "elseif"
            | "end"
            | "false"
            | "for"
            | "function"
            | "goto"
            | "if"
            | "in"
            | "local"
            | "nil"
            | "not"
            | "or"
            | "repeat"
            | "return"
            | "then"
            | "true"
            | "until"
            | "while"
    )
}

fn is_lua_primitive_type_name(s: &str) -> bool {
    matches!(
        s,
        "any" | "unknown" | "boolean" | "number" | "integer" | "string" | "table" | "thread"
            | "userdata" | "lightuserdata" | "void" | "self"
    )
}

const CORE_UNITY_FALLBACK_TYPE_NAMES: &[&str] = &[
    "UnityEngine.Object",
    "UnityEngine.Vector2",
    "UnityEngine.Vector3",
    "UnityEngine.Quaternion",
    "UnityEngine.Color",
    "UnityEngine.Component",
    "UnityEngine.Transform",
    "UnityEngine.RectTransform",
    "UnityEngine.GameObject",
    "UnityEngine.MonoBehaviour",
    "UnityEngine.ScriptableObject",
    "UnityEngine.Time",
    "UnityEngine.Debug",
    "UnityEngine.Application",
    "UnityEngine.UI.Button",
    "UnityEngine.UI.Text",
    "UnityEngine.UI.Image",
    "TMPro.TMP_Text",
];

const XLUA_BUILTIN_GLOBAL_STUB: &str = r#"---@class xlua
---@field [string] any
xlua = {}
---@param csType any
function xlua.private_accessible(csType) end
---@param csType any
---@param methodName string|table
---@param func? function
function xlua.hotfix(csType, methodName, func) end
---@param obj any
---@param csType any
---@return any
function xlua.cast(obj, csType) end
---@param csType any
---@param memberName string
---@param ... any
---@return any
function xlua.access(csType, memberName, ...) end
---@param csType any
---@param methodName string
---@param ... any
---@return function
function xlua.get_generic_method(csType, methodName, ...) end
---@param csType any
---@param methodName string
---@param ... any
function xlua.import_generic_method(csType, methodName, ...) end
---@param obj any
---@return any
function xlua.structclone(obj) end
---@param obj any
function xlua.clear(obj) end
"#;

const CJSON_BUILTIN_STUB: &str = r#"--- Built-in Lua CJSON module registered via C# `AddBuildin("cjson", ...)`.
---@class cjson
---@field null lightuserdata
---@field empty_array lightuserdata
---@field [string] any
cjson = {}
---@param value any
---@return string
function cjson.encode(value) end
---@param json string
---@return any
function cjson.decode(json) end
"#;

const CORE_UNITY_FALLBACK_STUBS: &str = r#"CS.UnityEngine = {}
CS.UnityEngine.UI = {}
CS.TMPro = {}

---@class CS.UnityEngine.Object
---@field name string
local _UnityObject = {}
---@param obj CS.UnityEngine.Object
---@param t? number
function CS.UnityEngine.Object.Destroy(obj, t) end
---@param original CS.UnityEngine.Object
---@param parent? CS.UnityEngine.Transform
---@return CS.UnityEngine.Object
function CS.UnityEngine.Object.Instantiate(original, parent) end
CS.UnityEngine.Object = _UnityObject

---@class CS.UnityEngine.Vector2
---@field x number
---@field y number
---@field zero CS.UnityEngine.Vector2
---@field one CS.UnityEngine.Vector2
---@overload fun(x?: number, y?: number): CS.UnityEngine.Vector2
CS.UnityEngine.Vector2 = {}

---@class CS.UnityEngine.Vector3
---@field x number
---@field y number
---@field z number
---@field zero CS.UnityEngine.Vector3
---@field one CS.UnityEngine.Vector3
---@field up CS.UnityEngine.Vector3
---@field forward CS.UnityEngine.Vector3
---@overload fun(x?: number, y?: number, z?: number): CS.UnityEngine.Vector3
CS.UnityEngine.Vector3 = {}

---@class CS.UnityEngine.Quaternion
---@field x number
---@field y number
---@field z number
---@field w number
---@field identity CS.UnityEngine.Quaternion
CS.UnityEngine.Quaternion = {}
---@param x number
---@param y number
---@param z number
---@return CS.UnityEngine.Quaternion
function CS.UnityEngine.Quaternion.Euler(x, y, z) end

---@class CS.UnityEngine.Color
---@field r number
---@field g number
---@field b number
---@field a number
---@field white CS.UnityEngine.Color
---@field black CS.UnityEngine.Color
---@overload fun(r: number, g: number, b: number, a?: number): CS.UnityEngine.Color
CS.UnityEngine.Color = {}

---@class CS.UnityEngine.Component : CS.UnityEngine.Object
---@field gameObject CS.UnityEngine.GameObject
---@field transform CS.UnityEngine.Transform
---@field tag string
CS.UnityEngine.Component = {}
---@param type CS.System.Type|string
---@return CS.UnityEngine.Component
function CS.UnityEngine.Component:GetComponent(type) end
---@param type CS.System.Type|string
---@return CS.UnityEngine.Component
function CS.UnityEngine.Component:GetComponentInChildren(type) end

---@class CS.UnityEngine.Transform : CS.UnityEngine.Component
---@field position CS.UnityEngine.Vector3
---@field localPosition CS.UnityEngine.Vector3
---@field rotation CS.UnityEngine.Quaternion
---@field localRotation CS.UnityEngine.Quaternion
---@field localEulerAngles CS.UnityEngine.Vector3
---@field localScale CS.UnityEngine.Vector3
---@field parent CS.UnityEngine.Transform
---@field childCount integer
CS.UnityEngine.Transform = {}
---@param path string
---@return CS.UnityEngine.Transform
function CS.UnityEngine.Transform:Find(path) end
---@param index integer
---@return CS.UnityEngine.Transform
function CS.UnityEngine.Transform:GetChild(index) end
---@param parent CS.UnityEngine.Transform
---@param worldPositionStays? boolean
function CS.UnityEngine.Transform:SetParent(parent, worldPositionStays) end

---@class CS.UnityEngine.RectTransform : CS.UnityEngine.Transform
---@field anchoredPosition CS.UnityEngine.Vector2
---@field sizeDelta CS.UnityEngine.Vector2
---@field anchorMin CS.UnityEngine.Vector2
---@field anchorMax CS.UnityEngine.Vector2
---@field pivot CS.UnityEngine.Vector2
CS.UnityEngine.RectTransform = {}

---@class CS.UnityEngine.GameObject : CS.UnityEngine.Object
---@field transform CS.UnityEngine.Transform
---@field activeSelf boolean
---@field activeInHierarchy boolean
---@field layer integer
---@field tag string
---@overload fun(name?: string): CS.UnityEngine.GameObject
CS.UnityEngine.GameObject = {}
---@param value boolean
function CS.UnityEngine.GameObject:SetActive(value) end
---@param type CS.System.Type|string
---@return CS.UnityEngine.Component
function CS.UnityEngine.GameObject:GetComponent(type) end
---@param type CS.System.Type|string
---@return CS.UnityEngine.Component
function CS.UnityEngine.GameObject:AddComponent(type) end
---@param name string
---@return CS.UnityEngine.GameObject
function CS.UnityEngine.GameObject.Find(name) end

---@class CS.UnityEngine.MonoBehaviour : CS.UnityEngine.Component
---@field enabled boolean
CS.UnityEngine.MonoBehaviour = {}

---@class CS.UnityEngine.ScriptableObject : CS.UnityEngine.Object
CS.UnityEngine.ScriptableObject = {}

---@class CS.UnityEngine.Time
---@field time number
---@field deltaTime number
---@field unscaledDeltaTime number
---@field fixedDeltaTime number
---@field timeScale number
---@field frameCount integer
CS.UnityEngine.Time = {}

---@class CS.UnityEngine.Debug
CS.UnityEngine.Debug = {}
---@param message any
function CS.UnityEngine.Debug.Log(message) end
---@param message any
function CS.UnityEngine.Debug.LogWarning(message) end
---@param message any
function CS.UnityEngine.Debug.LogError(message) end

---@class CS.UnityEngine.Application
---@field dataPath string
---@field persistentDataPath string
---@field streamingAssetsPath string
---@field platform any
---@field isPlaying boolean
---@field targetFrameRate integer
CS.UnityEngine.Application = {}

---@class CS.UnityEngine.UI.Button : CS.UnityEngine.Component
---@field interactable boolean
---@field onClick { AddListener: fun(self: any, call: fun()), RemoveAllListeners: fun(self: any) }
CS.UnityEngine.UI.Button = {}

---@class CS.UnityEngine.UI.Text : CS.UnityEngine.Component
---@field text string
---@field color CS.UnityEngine.Color
CS.UnityEngine.UI.Text = {}

---@class CS.UnityEngine.UI.Image : CS.UnityEngine.Component
---@field sprite any
---@field color CS.UnityEngine.Color
---@field fillAmount number
CS.UnityEngine.UI.Image = {}

---@class CS.TMPro.TMP_Text : CS.UnityEngine.Component
---@field text string
---@field color CS.UnityEngine.Color
CS.TMPro.TMP_Text = {}
"#;

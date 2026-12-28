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
use crate::source_index::{SourceIndex, SourceLocation};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnityScanReport {
    pub scanned_cs_files: usize,
    pub scanned_wrap_files: usize,
    pub scanned_dlls: usize,
    pub extracted_types: usize,
    pub cs_source_locations: usize,
    pub emitted_core_unity_fallback: bool,
    pub unity_managed_dir: Option<String>,
    pub output_file: Option<String>,
    pub changed: bool,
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
    let assets_dir = unity_root.join("Assets");
    let scan_root = if assets_dir.is_dir() {
        assets_dir.as_path()
    } else {
        unity_root
    };

    // Fast pre-scan of workspace Lua files to see which `CS.<Ns>.*` namespaces Lua actually uses
    let referenced_cs_prefixes = collect_lua_referenced_cs_prefixes(workspace_root);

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
    let mut scanned_cs_files = 0usize;
    let mut scanned_wrap_files = 0usize;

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
            parse_cs_source_file(&content, &rel, &mut types);
        }
    }

    // 3. Register EVERY C# type/method/field with a real `.cs` source location in `SourceIndex`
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

    let editor_api_exists = has_editor_exported_unity_api(workspace_root);
    let dll_has_unity_core = types.contains_key("UnityEngine.GameObject");
    let emit_core_fallback = !editor_api_exists && !dll_has_unity_core;

    // On massive Unity repos (2,000+ C# classes), emit all Lua-referenced CS namespaces,
    // xLua-wrapped types, and core UnityEngine/UI/TMPro types so `unity_xlua_scan.d.lua`
    // stays lean and fast for LSP startup indexing while `source_index.json` covers 100%!
    let emitted_types = filter_emitted_cs_types(&types, &referenced_cs_prefixes);
    let rendered = render_unity_xlua_meta(&emitted_types, emit_core_fallback);

    fs::create_dir_all(out_dir)?;
    let out_file = out_dir.join("unity_xlua_scan.d.lua");
    let changed = write_if_changed(&out_file, &rendered)?;

    Ok(UnityScanReport {
        scanned_cs_files,
        scanned_wrap_files,
        scanned_dlls: dll_stats.scanned_dlls,
        extracted_types: emitted_types.len(),
        cs_source_locations,
        emitted_core_unity_fallback: emit_core_fallback,
        unity_managed_dir: dll_stats.unity_managed_dir,
        output_file: Some(out_file.to_string_lossy().to_string()),
        changed,
    })
}

pub fn collect_lua_referenced_cs_prefixes(workspace_root: &Path) -> BTreeSet<String> {
    let mut prefixes = BTreeSet::new();
    for path in collect_workspace_lua_files(workspace_root) {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if !content.contains("CS.") {
            continue;
        }
        let bytes = content.as_bytes();
        let mut i = 0usize;
        while let Some(pos) = content[i..].find("CS.") {
            let start = i + pos + 3;
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'.')
            {
                end += 1;
            }
            let chain = content[start..end].trim_end_matches('.');
            if !chain.is_empty() {
                let parts: Vec<&str> = chain.split('.').filter(|s| !s.is_empty()).collect();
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
            i = end.max(start);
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
/// AND extract member signatures even when DLLs haven't been compiled yet.
fn parse_cs_source_file(content: &str, rel_path: &str, types: &mut BTreeMap<String, CsTypeMeta>) {
    let mut current_namespace = String::new();
    let mut current_type: Option<String> = None;
    let mut type_brace_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut pending_xlua_attr = false;
    let mut pending_xml_doc_lines: Vec<String> = Vec::new();
    let is_editor_script = rel_path.contains("/Editor/") || rel_path.starts_with("Editor/");
    if is_editor_script {
        return;
    }

    for (line_idx, raw_line) in content.lines().enumerate() {
        let line_no = line_idx + 1;
        let trimmed_raw = raw_line.trim();

        // Capture C# XML documentation comments (`/// ...`) directly preceding declarations
        if let Some(doc_rest) = trimmed_raw.strip_prefix("///") {
            pending_xml_doc_lines.push(doc_rest.trim().to_string());
            continue;
        }

        if trimmed_raw.is_empty() {
            // Blank line separates detached comment blocks from declarations
            if !pending_xlua_attr {
                pending_xml_doc_lines.clear();
            }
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

        let line = strip_line_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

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
                    || content.contains("public class ")
                    || content.contains("public struct ");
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
                    type_brace_depth = brace_depth + 1;
                }
            }
        } else if let Some(ref active_type) = current_type
            && brace_depth == type_brace_depth
        {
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
                    if current_type.is_some() && brace_depth < type_brace_depth {
                        current_type = None;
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

    // Method: `<RetType> <Name>(<Params>)`
    if let Some(lparen) = rest.find('(')
        && let Some(rparen) = rest[lparen + 1..].find(')')
    {
        let before_paren = rest[..lparen].trim();
        let params_str = &rest[lparen + 1..lparen + 1 + rparen];
        let mut split = before_paren.rsplitn(2, char::is_whitespace);
        let raw_name = split.next().unwrap_or("").trim();
        let raw_ret = split.next().unwrap_or("").trim();
        let method_name = raw_name.split('<').next().unwrap_or(raw_name).trim();
        if !raw_ret.is_empty() && is_valid_ident(method_name) {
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
    if !field_type.is_empty() && is_valid_ident(field_name) {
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
        _ if base.contains('.') => base.to_string(),
        _ if !current_ns.is_empty() => format!("{}.{}", current_ns, base),
        _ => base.to_string(),
    }
}

fn render_unity_xlua_meta(
    types: &BTreeMap<String, &CsTypeMeta>,
    emit_core_fallback: bool,
) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated by emmy_luals (Offline .NET DLL + C# Source + xLua Scanner).\n");
    out.push_str("-- Supports CS.* completion, type checking, and direct Go-To-Definition to .cs files.\n\n");

    out.push_str("---@class CS\nCS = {}\n\n");
    out.push_str("---@param csType any\n---@return CS.System.Type\nfunction typeof(csType) end\n\n");
    out.push_str("---@class CS.System.Type\n---@field Name string\n---@field FullName string\n\n");

    if emit_core_fallback {
        out.push_str(CORE_UNITY_FALLBACK_STUBS);
        out.push('\n');
    }

    let mut namespaces = BTreeSet::new();
    for full_name in types.keys() {
        let parts: Vec<&str> = full_name.split('.').collect();
        if parts.len() > 1 {
            let mut acc = String::from("CS");
            for part in &parts[..parts.len() - 1] {
                acc.push('.');
                acc.push_str(part);
                namespaces.insert(acc.clone());
            }
        }
    }

    for ns in &namespaces {
        if emit_core_fallback
            && matches!(
                ns.as_str(),
                "CS.UnityEngine" | "CS.UnityEngine.UI" | "CS.TMPro" | "CS.System"
            )
        {
            continue;
        }
        out.push_str(&format!("{} = {{}}\n", ns));
    }
    if !namespaces.is_empty() {
        out.push('\n');
    }

    for meta in types.values() {
        let cs_class = format!("CS.{}", meta.full_name);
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

    out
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

fn strip_line_comment(line: &str) -> &str {
    line.split("//").next().unwrap_or(line)
}

pub fn is_valid_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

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

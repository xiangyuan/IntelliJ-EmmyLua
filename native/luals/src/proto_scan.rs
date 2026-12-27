use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::oop_synth::write_if_changed;
use crate::project_detect::{is_ignored_dir, rel_to_posix};
use crate::source_index::{SourceIndex, SourceLocation};
use crate::unity_scan::is_valid_ident;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtoScanReport {
    pub scanned_files: usize,
    pub messages_count: usize,
    pub enums_count: usize,
    pub output_file: Option<String>,
    pub changed: bool,
}

#[derive(Debug, Clone)]
struct ProtoMessage {
    full_name: String,
    fields: Vec<(String, String, Option<String>)>, // (name, lua_type, comment)
    loc: SourceLocation,
}

#[derive(Debug, Clone)]
struct ProtoEnum {
    full_name: String,
    values: Vec<(String, i64)>,
    loc: SourceLocation,
}

/// Pure-Rust offline parser for Protobuf (`.proto`, proto2/proto3) and Sproto (`.sproto`)
/// files. Generates `.emmy/generated/proto_meta.d.lua` and populates `SourceIndex` so Lua
/// code referencing protocol messages/fields gets full completion, type checking, and
/// direct Ctrl+Click jump into the `.proto` / `.sproto` definition!
pub fn scan_protocols(
    workspace_root: &Path,
    out_dir: &Path,
    source_index: &mut SourceIndex,
) -> Result<ProtoScanReport, std::io::Error> {
    let mut scanned_files = 0usize;
    let mut messages: BTreeMap<String, ProtoMessage> = BTreeMap::new();
    let mut enums: BTreeMap<String, ProtoEnum> = BTreeMap::new();

    for entry in WalkDir::new(workspace_root)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        if ext != "proto" && ext != "sproto" {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let rel = path
            .strip_prefix(workspace_root)
            .map(rel_to_posix)
            .unwrap_or_else(|_| path.to_string_lossy().to_string());
        scanned_files += 1;

        if ext == "proto" {
            parse_protobuf(&content, &rel, &mut messages, &mut enums);
        } else {
            parse_sproto(&content, &rel, &mut messages);
        }
    }

    for msg in messages.values() {
        source_index.register_symbol(&msg.full_name, msg.loc.clone());
        if let Some(short) = msg.full_name.rsplit('.').next() {
            source_index.register_string_target(format!("Net.Send:{}", msg.full_name), msg.loc.clone());
            source_index.register_string_target(format!("Net.Send:{}", short), msg.loc.clone());
            source_index.register_string_target(format!("pb.decode:{}", msg.full_name), msg.loc.clone());
            source_index.register_string_target(format!("pb.encode:{}", msg.full_name), msg.loc.clone());
        }
    }
    for en in enums.values() {
        source_index.register_symbol(&en.full_name, en.loc.clone());
    }

    let rendered = render_proto_meta_lua(&messages, &enums);
    fs::create_dir_all(out_dir)?;
    let out_file = out_dir.join("proto_meta.d.lua");
    let changed = write_if_changed(&out_file, &rendered)?;

    Ok(ProtoScanReport {
        scanned_files,
        messages_count: messages.len(),
        enums_count: enums.len(),
        output_file: Some(out_file.to_string_lossy().to_string()),
        changed,
    })
}

fn parse_protobuf(
    content: &str,
    rel_path: &str,
    messages: &mut BTreeMap<String, ProtoMessage>,
    enums: &mut BTreeMap<String, ProtoEnum>,
) {
    let mut package = String::new();
    let mut scope_stack: Vec<(bool, String)> = Vec::new(); // (is_enum, full_name)
    let mut in_oneof = false;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let (code_part, comment_part) = match raw_line.split_once("//") {
            Some((c, cm)) => (c.trim(), Some(cm.trim().to_string())),
            None => (raw_line.trim(), None),
        };
        if code_part.is_empty() {
            continue;
        }

        if let Some(rest) = code_part.strip_prefix("package ") {
            package = rest.trim_end_matches(';').trim().to_string();
            continue;
        }

        if code_part.starts_with("oneof ") && code_part.contains('{') {
            in_oneof = true;
            continue;
        }

        if let Some(rest) = code_part.strip_prefix("message ") {
            let name = rest
                .split(['{', ' ', '\t'])
                .next()
                .unwrap_or("")
                .trim();
            if is_valid_ident(name) {
                let full = qualify_proto_name(&package, &scope_stack, name);
                messages.entry(full.clone()).or_insert_with(|| ProtoMessage {
                    full_name: full.clone(),
                    fields: Vec::new(),
                    loc: SourceLocation::new(rel_path, line_no, "proto_message"),
                });
                if code_part.contains('{') && !code_part.contains('}') {
                    scope_stack.push((false, full));
                }
            }
            continue;
        }

        if let Some(rest) = code_part.strip_prefix("enum ") {
            let name = rest
                .split(['{', ' ', '\t'])
                .next()
                .unwrap_or("")
                .trim();
            if is_valid_ident(name) {
                let full = qualify_proto_name(&package, &scope_stack, name);
                enums.entry(full.clone()).or_insert_with(|| ProtoEnum {
                    full_name: full.clone(),
                    values: Vec::new(),
                    loc: SourceLocation::new(rel_path, line_no, "proto_enum"),
                });
                if code_part.contains('{') && !code_part.contains('}') {
                    scope_stack.push((true, full));
                }
            }
            continue;
        }

        if code_part.starts_with('}') {
            if in_oneof {
                in_oneof = false;
            } else {
                scope_stack.pop();
            }
            continue;
        }

        if let Some((is_enum, active_name)) = scope_stack.last().cloned() {
            if is_enum {
                if let Some((lhs, rhs)) = code_part.split_once('=') {
                    let ident = lhs.trim();
                    let val_str = rhs
                        .split([';', '['])
                        .next()
                        .map(str::trim)
                        .unwrap_or("0");
                    if is_valid_ident(ident)
                        && let Ok(val) = val_str.parse::<i64>()
                        && let Some(en) = enums.get_mut(&active_name)
                    {
                        en.values.push((ident.to_string(), val));
                    }
                }
            } else if !code_part.starts_with("option ")
                && !code_part.starts_with("reserved ")
                && !code_part.starts_with("extensions ")
                && let Some((fname, fty)) = parse_proto_field(code_part, &package)
                && let Some(msg) = messages.get_mut(&active_name)
            {
                msg.fields.push((fname, fty, comment_part));
            }
        }
    }
}

fn parse_proto_field(line: &str, package: &str) -> Option<(String, String)> {
    let before_eq = line.split('=').next()?.trim();

    // Handle `map<K, V> field_name`
    if let Some(rest) = before_eq.strip_prefix("map<")
        && let Some((kv, after)) = rest.split_once('>')
        && let Some((k, v)) = kv.split_once(',')
    {
        let fname = after.trim();
        if is_valid_ident(fname) {
            let kt = map_proto_type(k.trim(), package);
            let vt = map_proto_type(v.trim(), package);
            return Some((fname.to_string(), format!("table<{}, {}>", kt, vt)));
        }
    }

    let tokens: Vec<&str> = before_eq.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }

    let (is_repeated, is_optional, type_tok, name_tok) = match tokens[0] {
        "repeated" if tokens.len() >= 3 => (true, false, tokens[1], tokens[2]),
        "optional" if tokens.len() >= 3 => (false, true, tokens[1], tokens[2]),
        "required" if tokens.len() >= 3 => (false, false, tokens[1], tokens[2]),
        _ => (false, false, tokens[0], tokens[1]),
    };

    if !is_valid_ident(name_tok) {
        return None;
    }

    let base_ty = map_proto_type(type_tok, package);
    let final_ty = if is_repeated {
        format!("{}[]", base_ty)
    } else if is_optional {
        format!("{}?", base_ty)
    } else {
        base_ty
    };
    Some((name_tok.to_string(), final_ty))
}

fn map_proto_type(raw: &str, package: &str) -> String {
    match raw {
        "int32" | "int64" | "uint32" | "uint64" | "sint32" | "sint64" | "fixed32" | "fixed64"
        | "sfixed32" | "sfixed64" => "integer".to_string(),
        "float" | "double" => "number".to_string(),
        "bool" => "boolean".to_string(),
        "string" | "bytes" => "string".to_string(),
        other => {
            let cleaned = other.trim_start_matches('.');
            if cleaned.contains('.') || package.is_empty() {
                cleaned.to_string()
            } else {
                format!("{}.{}", package, cleaned)
            }
        }
    }
}

fn parse_sproto(
    content: &str,
    rel_path: &str,
    messages: &mut BTreeMap<String, ProtoMessage>,
) {
    let mut current_msg: Option<String> = None;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('.') && line.contains('{') {
            let name = line
                .trim_start_matches('.')
                .split(['{', ' ', '\t'])
                .next()
                .unwrap_or("")
                .trim();
            if is_valid_ident(name) {
                messages.entry(name.to_string()).or_insert_with(|| ProtoMessage {
                    full_name: name.to_string(),
                    fields: Vec::new(),
                    loc: SourceLocation::new(rel_path, line_no, "proto_message"),
                });
                current_msg = Some(name.to_string());
            }
            continue;
        }
        if line.starts_with('}') {
            current_msg = None;
            continue;
        }
        if let Some(ref msg_name) = current_msg
            && let Some((lhs, rhs)) = line.split_once(':')
        {
            let fname = lhs.split_whitespace().next().unwrap_or("").trim();
            let raw_ty = rhs.split_whitespace().next().unwrap_or("").trim();
            if is_valid_ident(fname) && !raw_ty.is_empty() {
                let (is_arr, inner) = match raw_ty.strip_prefix('*') {
                    Some(t) => (true, t),
                    None => (false, raw_ty),
                };
                let mapped = match inner {
                    "integer" => "integer".to_string(),
                    "boolean" => "boolean".to_string(),
                    "string" | "binary" => "string".to_string(),
                    "double" => "number".to_string(),
                    other => other.to_string(),
                };
                let lua_ty = if is_arr {
                    format!("{}[]", mapped)
                } else {
                    mapped
                };
                if let Some(m) = messages.get_mut(msg_name) {
                    m.fields.push((fname.to_string(), lua_ty, None));
                }
            }
        }
    }
}

fn qualify_proto_name(package: &str, stack: &[(bool, String)], name: &str) -> String {
    if let Some((_, parent)) = stack.last() {
        format!("{}.{}", parent, name)
    } else if !package.is_empty() {
        format!("{}.{}", package, name)
    } else {
        name.to_string()
    }
}

fn render_proto_meta_lua(
    messages: &BTreeMap<String, ProtoMessage>,
    enums: &BTreeMap<String, ProtoEnum>,
) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated by emmy_luals (Offline .proto / .sproto Protocol Indexer).\n\n");

    if messages.is_empty() && enums.is_empty() {
        return out;
    }

    for en in enums.values() {
        out.push_str(&en.loc.format_marker());
        out.push('\n');
        out.push_str(&format!("---@enum {}\n", en.full_name));
        out.push_str(&format!(
            "local __proto_enum_{} = {{\n",
            en.full_name.replace('.', "_")
        ));
        for (k, v) in &en.values {
            out.push_str(&format!("    {} = {},\n", k, v));
        }
        out.push_str("}\n\n");
    }

    for msg in messages.values() {
        out.push_str(&msg.loc.format_marker());
        out.push('\n');
        out.push_str(&format!("---@class {}\n", msg.full_name));
        for (fname, fty, comment) in &msg.fields {
            if let Some(cm) = comment
                && !cm.is_empty()
            {
                out.push_str(&format!("---@field {} {} @{}\n", fname, fty, cm));
            } else {
                out.push_str(&format!("---@field {} {}\n", fname, fty));
            }
        }
        out.push_str(&format!(
            "local __proto_msg_{} = {{}}\n\n",
            msg.full_name.replace('.', "_")
        ));
    }

    // Emit typed `pb.decode` / `pb.encode` overloads when messages exist
    if !messages.is_empty() {
        let names_union = messages
            .keys()
            .map(|k| format!("\"{}\"", k))
            .collect::<Vec<_>>()
            .join(" | ");
        out.push_str(&format!("---@alias ProtoMessageName {}\n\n", names_union));

        out.push_str("---@class pb\npb = {}\n");
        for msg in messages.values() {
            out.push_str(&msg.loc.format_marker());
            out.push('\n');
            out.push_str(&format!(
                "---@overload fun(name: \"{}\", bytes: string): {}\n",
                msg.full_name, msg.full_name
            ));
        }
        out.push_str("function pb.decode(name, bytes) end\n\n");

        for msg in messages.values() {
            out.push_str(&msg.loc.format_marker());
            out.push('\n');
            out.push_str(&format!(
                "---@overload fun(name: \"{}\", data: {}): string\n",
                msg.full_name, msg.full_name
            ));
        }
        out.push_str("function pb.encode(name, data) end\n\n");
    }

    out
}

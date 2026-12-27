use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use emmylua_parser::{
    LuaAstNode, LuaExpr, LuaIndexKey, LuaLiteralToken, LuaParser, LuaReturnStat, ParserConfig,
};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::oop_synth::{infer_simple_expr_type, write_if_changed};
use crate::project_detect::{is_ignored_dir, rel_to_posix};
use crate::source_index::{SourceIndex, SourceLocation};
use crate::unity_scan::is_valid_ident;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigScanReport {
    pub scanned_tables: usize,
    pub output_file: Option<String>,
    pub changed: bool,
}

#[derive(Debug, Clone)]
struct ConfigTableSchema {
    table_name: String,
    key_type: String,
    fields: BTreeMap<String, String>,
    sample_ids: Vec<(String, Option<String>)>, // (id_literal, optional display name)
    loc: SourceLocation,
}

const DEFAULT_CONFIG_DIR_HINTS: &[&str] = &[
    "config",
    "configs",
    "cfg",
    "tables",
    "table",
    "data",
    "gamedata",
    "excel",
];

/// Offline config-table schema indexer for:
/// - Exported Lua config tables (`return { [1001] = { id = 1001, name = "Sword", atk = 50 } }`)
/// - JSON config tables (array of objects or `{ "1001": { ... } }`)
/// - CSV config tables (header row + sample value type inference)
///
/// Generates `.emmy/generated/config_meta.d.lua` with `Cfg.<Name>Row` & `Cfg.<Name>` definitions
/// plus `SourceIndex` entries so Ctrl+Click jumps straight to the config table file.
pub fn scan_config_tables(
    workspace_root: &Path,
    out_dir: &Path,
    configured_dirs: &[String],
    source_index: &mut SourceIndex,
) -> Result<ConfigScanReport, std::io::Error> {
    let mut schemas: BTreeMap<String, ConfigTableSchema> = BTreeMap::new();

    for entry in WalkDir::new(workspace_root)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(rel_path) = path.strip_prefix(workspace_root) else {
            continue;
        };
        let rel = rel_to_posix(rel_path);
        if !is_in_config_dir(&rel, configured_dirs) {
            continue;
        }

        let lower = rel.to_ascii_lowercase();
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        // Skip huge files (> 4 MB) to keep indexing instantaneous
        if content.len() > 4 * 1024 * 1024 {
            continue;
        }

        let Some(table_name) = derive_config_table_name(path) else {
            continue;
        };

        let parsed = if lower.ends_with(".lua") || lower.ends_with(".lua.txt") {
            parse_lua_config_table(&content, &table_name, &rel)
        } else if lower.ends_with(".json") && !lower.ends_with(".emmyrc.json") && !lower.ends_with("package.json") {
            parse_json_config_table(&content, &table_name, &rel)
        } else if lower.ends_with(".csv") {
            parse_csv_config_table(&content, &table_name, &rel)
        } else {
            None
        };

        if let Some(schema) = parsed {
            source_index.register_symbol(format!("Cfg.{}", schema.table_name), schema.loc.clone());
            source_index.register_symbol(
                format!("Cfg.{}Row", schema.table_name),
                schema.loc.clone(),
            );
            schemas.insert(schema.table_name.clone(), schema);
        }
    }

    let rendered = render_config_meta_lua(&schemas);
    fs::create_dir_all(out_dir)?;
    let out_file = out_dir.join("config_meta.d.lua");
    let changed = write_if_changed(&out_file, &rendered)?;

    Ok(ConfigScanReport {
        scanned_tables: schemas.len(),
        output_file: Some(out_file.to_string_lossy().to_string()),
        changed,
    })
}

fn is_in_config_dir(rel_posix: &str, configured_dirs: &[String]) -> bool {
    if !configured_dirs.is_empty() {
        return configured_dirs
            .iter()
            .any(|dir| rel_posix.starts_with(dir.trim_end_matches('/')));
    }
    rel_posix
        .split('/')
        .rev()
        .skip(1) // skip file name
        .any(|seg| {
            let lower = seg.to_ascii_lowercase();
            DEFAULT_CONFIG_DIR_HINTS.contains(&lower.as_str())
        })
}

fn derive_config_table_name(path: &Path) -> Option<String> {
    let fname = path.file_name()?.to_str()?;
    let stem = fname
        .strip_suffix(".lua.txt")
        .or_else(|| fname.strip_suffix(".lua"))
        .or_else(|| fname.strip_suffix(".json"))
        .or_else(|| fname.strip_suffix(".csv"))?;
    let cleaned = stem
        .strip_prefix("cfg_")
        .or_else(|| stem.strip_prefix("Cfg_"))
        .or_else(|| stem.strip_prefix("tb_"))
        .unwrap_or(stem);
    if is_valid_ident(cleaned) {
        Some(cleaned.to_string())
    } else {
        None
    }
}

fn parse_lua_config_table(
    content: &str,
    table_name: &str,
    rel_path: &str,
) -> Option<ConfigTableSchema> {
    let tree = LuaParser::parse(content, ParserConfig::default());
    let chunk = tree.get_chunk_node();
    let ret_stat = chunk.descendants::<LuaReturnStat>().last()?;
    let LuaExpr::TableExpr(root_tbl) = ret_stat.get_expr_list().next()? else {
        return None;
    };

    let mut key_type = "integer".to_string();
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut sample_ids: Vec<(String, Option<String>)> = Vec::new();
    let mut row_count = 0usize;

    for (entry_field, entry_key) in root_tbl.get_fields_with_keys() {
        let Some(LuaExpr::TableExpr(row_tbl)) = entry_field.get_value_expr() else {
            continue;
        };
        let id_str = match &entry_key {
            LuaIndexKey::Integer(i) => i.get_number_value().to_string(),
            LuaIndexKey::String(s) => {
                key_type = "string".to_string();
                format!("\"{}\"", s.get_value())
            }
            LuaIndexKey::Name(n) => {
                key_type = "string".to_string();
                format!("\"{}\"", n.get_name_text())
            }
            _ => continue,
        };

        let mut row_name: Option<String> = None;
        for (col_field, col_key) in row_tbl.get_fields_with_keys() {
            let col_name = match col_key {
                LuaIndexKey::Name(n) => n.get_name_text().to_string(),
                LuaIndexKey::String(s) => s.get_value(),
                _ => continue,
            };
            if !is_valid_ident(&col_name) {
                continue;
            }
            if let Some(val_expr) = col_field.get_value_expr() {
                let ty = infer_simple_expr_type(&val_expr);
                if matches!(col_name.as_str(), "name" | "Name" | "title" | "desc")
                    && let LuaExpr::LiteralExpr(lit) = &val_expr
                    && let Some(LuaLiteralToken::String(s)) = lit.get_literal()
                {
                    row_name = Some(s.get_value());
                }
                fields
                    .entry(col_name)
                    .and_modify(|existing| {
                        if existing == "any" && ty != "any" {
                            *existing = ty.clone();
                        }
                    })
                    .or_insert(ty);
            }
        }

        if sample_ids.len() < 32 {
            sample_ids.push((id_str, row_name));
        }
        row_count += 1;
        if row_count >= 64 {
            break;
        }
    }

    if fields.is_empty() {
        return None;
    }

    Some(ConfigTableSchema {
        table_name: table_name.to_string(),
        key_type,
        fields,
        sample_ids,
        loc: SourceLocation::new(rel_path, 1, "config_table"),
    })
}

fn parse_json_config_table(
    content: &str,
    table_name: &str,
    rel_path: &str,
) -> Option<ConfigTableSchema> {
    let val: serde_json::Value = serde_json::from_str(content).ok()?;
    let mut key_type = "integer".to_string();
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut sample_ids: Vec<(String, Option<String>)> = Vec::new();

    match &val {
        serde_json::Value::Array(arr) => {
            for item in arr.iter().take(64) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                collect_json_row_fields(obj, &mut fields);
                if sample_ids.len() < 32
                    && let Some(id_val) = obj.get("id").or_else(|| obj.get("Id")).or_else(|| obj.get("ID"))
                {
                    let name = obj
                        .get("name")
                        .or_else(|| obj.get("Name"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    sample_ids.push((id_val.to_string(), name));
                }
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter().take(64) {
                let Some(obj) = v.as_object() else {
                    continue;
                };
                if k.parse::<i64>().is_err() {
                    key_type = "string".to_string();
                }
                collect_json_row_fields(obj, &mut fields);
                if sample_ids.len() < 32 {
                    let name = obj
                        .get("name")
                        .or_else(|| obj.get("Name"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let id_disp = if k.parse::<i64>().is_ok() {
                        k.clone()
                    } else {
                        format!("\"{}\"", k)
                    };
                    sample_ids.push((id_disp, name));
                }
            }
        }
        _ => return None,
    }

    if fields.is_empty() {
        return None;
    }

    Some(ConfigTableSchema {
        table_name: table_name.to_string(),
        key_type,
        fields,
        sample_ids,
        loc: SourceLocation::new(rel_path, 1, "config_table"),
    })
}

fn collect_json_row_fields(
    obj: &serde_json::Map<String, serde_json::Value>,
    fields: &mut BTreeMap<String, String>,
) {
    for (k, v) in obj {
        if !is_valid_ident(k) {
            continue;
        }
        let ty = match v {
            serde_json::Value::Bool(_) => "boolean",
            serde_json::Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    "integer"
                } else {
                    "number"
                }
            }
            serde_json::Value::String(_) => "string",
            serde_json::Value::Array(_) => "table",
            serde_json::Value::Object(_) => "table",
            serde_json::Value::Null => "any",
        };
        fields
            .entry(k.clone())
            .and_modify(|e| {
                if e == "any" && ty != "any" {
                    *e = ty.to_string();
                } else if e == "integer" && ty == "number" {
                    *e = "number".to_string();
                }
            })
            .or_insert_with(|| ty.to_string());
    }
}

fn parse_csv_config_table(
    content: &str,
    table_name: &str,
    rel_path: &str,
) -> Option<ConfigTableSchema> {
    let mut lines = content.lines().filter(|l| !l.trim().is_empty());
    let header_line = lines.next()?;
    let headers: Vec<String> = header_line
        .split(',')
        .map(|s| s.trim().trim_matches('"').to_string())
        .collect();
    if headers.len() < 2 || !headers.iter().any(|h| is_valid_ident(h)) {
        return None;
    }

    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut sample_ids: Vec<(String, Option<String>)> = Vec::new();
    let mut key_type = "integer".to_string();

    for row in lines.take(64) {
        let cols: Vec<&str> = row.split(',').map(|s| s.trim().trim_matches('"')).collect();
        if let Some(first) = cols.first()
            && !first.is_empty()
        {
            if first.parse::<i64>().is_err() {
                key_type = "string".to_string();
            }
            if sample_ids.len() < 32 {
                let name = headers
                    .iter()
                    .position(|h| matches!(h.as_str(), "name" | "Name"))
                    .and_then(|i| cols.get(i))
                    .map(|s| s.to_string());
                let id_lit = if first.parse::<i64>().is_ok() {
                    first.to_string()
                } else {
                    format!("\"{}\"", first)
                };
                sample_ids.push((id_lit, name));
            }
        }
        for (idx, h) in headers.iter().enumerate() {
            if !is_valid_ident(h) {
                continue;
            }
            let val = cols.get(idx).copied().unwrap_or("");
            if val.is_empty() {
                fields.entry(h.clone()).or_insert_with(|| "any".to_string());
                continue;
            }
            let ty = if val == "true" || val == "false" {
                "boolean"
            } else if val.parse::<i64>().is_ok() {
                "integer"
            } else if val.parse::<f64>().is_ok() {
                "number"
            } else {
                "string"
            };
            fields
                .entry(h.clone())
                .and_modify(|e| {
                    if e == "any" {
                        *e = ty.to_string();
                    } else if e == "integer" && ty == "number" {
                        *e = "number".to_string();
                    } else if *e != ty {
                        *e = "string".to_string();
                    }
                })
                .or_insert_with(|| ty.to_string());
        }
    }

    if fields.is_empty() {
        return None;
    }

    Some(ConfigTableSchema {
        table_name: table_name.to_string(),
        key_type,
        fields,
        sample_ids,
        loc: SourceLocation::new(rel_path, 1, "config_table"),
    })
}

fn render_config_meta_lua(schemas: &BTreeMap<String, ConfigTableSchema>) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated by emmy_luals (Offline Config Table Schema Indexer).\n\n");

    if schemas.is_empty() {
        return out;
    }

    out.push_str("---@class Cfg\n");
    for schema in schemas.values() {
        out.push_str(&schema.loc.format_marker());
        out.push('\n');
        out.push_str(&format!(
            "---@field {} table<{}, Cfg.{}Row>\n",
            schema.table_name, schema.key_type, schema.table_name
        ));
    }
    out.push_str("Cfg = {}\n\n");

    for schema in schemas.values() {
        out.push_str(&schema.loc.format_marker());
        out.push('\n');
        if !schema.sample_ids.is_empty() {
            let preview: Vec<String> = schema
                .sample_ids
                .iter()
                .take(8)
                .map(|(id, name)| match name {
                    Some(n) => format!("{} ({})", id, n),
                    None => id.clone(),
                })
                .collect();
            out.push_str(&format!("--- Sample IDs: {}\n", preview.join(", ")));
        }
        out.push_str(&format!("---@class Cfg.{}Row\n", schema.table_name));
        for (fname, fty) in &schema.fields {
            out.push_str(&format!("---@field {} {}\n", fname, fty));
        }
        out.push_str(&format!("local __cfg_{}_row = {{}}\n\n", schema.table_name));
    }

    out
}

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::oop_synth::write_if_changed;
use crate::source_index::{SourceIndex, SourceLocation};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub source_note: String,
    #[serde(default)]
    pub globals: BTreeMap<String, RuntimeValueDesc>,
    #[serde(default)]
    pub classes: BTreeMap<String, RuntimeClassDesc>,
    #[serde(default)]
    pub functions: BTreeMap<String, RuntimeFunctionDesc>,
}

fn default_schema_version() -> u32 {
    1
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeValueDesc {
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    #[serde(default)]
    pub source_file: Option<String>,
    #[serde(default)]
    pub source_line: Option<usize>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeClassDesc {
    #[serde(default)]
    pub super_class: Option<String>,
    #[serde(default)]
    pub fields: BTreeMap<String, String>,
    #[serde(default)]
    pub methods: BTreeMap<String, RuntimeFunctionDesc>,
    #[serde(default)]
    pub source_file: Option<String>,
    #[serde(default)]
    pub source_line: Option<usize>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeFunctionDesc {
    #[serde(default)]
    pub params: Vec<RuntimeParamDesc>,
    #[serde(default)]
    pub returns: Vec<String>,
    #[serde(default)]
    pub is_colon: bool,
    #[serde(default)]
    pub source_file: Option<String>,
    #[serde(default)]
    pub source_line: Option<usize>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeParamDesc {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshotReport {
    pub found: bool,
    pub globals_count: usize,
    pub classes_count: usize,
    pub functions_count: usize,
    pub output_file: Option<String>,
    pub changed: bool,
}

/// Consumes a team-shared `.emmy/runtime-snapshot.json` (produced by CI smoke tests or
/// a teammate's run; requires ZERO local debugging!) and emits fallback `.d.lua` metadata
/// into `.emmy/generated/runtime_snapshot_meta.d.lua`, skipping any classes already defined
/// explicitly in user code.
pub fn consume_runtime_snapshot(
    workspace_root: &Path,
    out_dir: &Path,
    explicit_or_static_classes: &BTreeSet<String>,
    source_index: &mut SourceIndex,
) -> Result<RuntimeSnapshotReport, std::io::Error> {
    let snapshot_path = workspace_root.join(".emmy").join("runtime-snapshot.json");
    if !snapshot_path.is_file() {
        return Ok(RuntimeSnapshotReport {
            found: false,
            globals_count: 0,
            classes_count: 0,
            functions_count: 0,
            output_file: None,
            changed: false,
        });
    }

    let raw = fs::read_to_string(&snapshot_path)?;
    let snapshot: RuntimeSnapshot = serde_json::from_str(&raw).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Invalid .emmy/runtime-snapshot.json: {}", e),
        )
    })?;

    for (cls_name, cls) in &snapshot.classes {
        if let Some(sf) = &cls.source_file {
            source_index.register_symbol(
                cls_name,
                SourceLocation::new(sf, cls.source_line.unwrap_or(1), "lua_class"),
            );
        }
        for (mname, mdesc) in &cls.methods {
            if let Some(sf) = &mdesc.source_file {
                let sep = if mdesc.is_colon { ":" } else { "." };
                source_index.register_symbol(
                    format!("{}{}{}", cls_name, sep, mname),
                    SourceLocation::new(sf, mdesc.source_line.unwrap_or(1), "lua_method"),
                );
            }
        }
    }

    let rendered = render_snapshot_meta_lua(&snapshot, explicit_or_static_classes);
    fs::create_dir_all(out_dir)?;
    let out_file = out_dir.join("runtime_snapshot_meta.d.lua");
    let changed = write_if_changed(&out_file, &rendered)?;

    Ok(RuntimeSnapshotReport {
        found: true,
        globals_count: snapshot.globals.len(),
        classes_count: snapshot.classes.len(),
        functions_count: snapshot.functions.len(),
        output_file: Some(out_file.to_string_lossy().to_string()),
        changed,
    })
}

/// Merges an incoming snapshot JSON file (e.g. from a CI run) into the workspace's
/// `.emmy/runtime-snapshot.json`, unioning types and deduplicating entries.
pub fn merge_runtime_snapshot_file(
    workspace_root: &Path,
    incoming_path: &Path,
) -> Result<RuntimeSnapshot, std::io::Error> {
    let target_dir = workspace_root.join(".emmy");
    fs::create_dir_all(&target_dir)?;
    let target_path = target_dir.join("runtime-snapshot.json");

    let mut base: RuntimeSnapshot = if target_path.is_file() {
        let raw = fs::read_to_string(&target_path)?;
        serde_json::from_str(&raw).unwrap_or_default()
    } else {
        RuntimeSnapshot::default()
    };

    let incoming_raw = fs::read_to_string(incoming_path)?;
    let incoming: RuntimeSnapshot = serde_json::from_str(&incoming_raw).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Invalid incoming snapshot JSON: {}", e),
        )
    })?;

    for (gname, gval) in incoming.globals {
        base.globals
            .entry(gname)
            .and_modify(|existing| {
                existing.ty = union_type_strings(&existing.ty, &gval.ty);
                for (fk, fv) in &gval.fields {
                    existing
                        .fields
                        .entry(fk.clone())
                        .and_modify(|ev| *ev = union_type_strings(ev, fv))
                        .or_insert_with(|| fv.clone());
                }
            })
            .or_insert(gval);
    }

    for (cname, cval) in incoming.classes {
        base.classes
            .entry(cname)
            .and_modify(|existing| {
                if existing.super_class.is_none() {
                    existing.super_class = cval.super_class.clone();
                }
                for (fk, fv) in &cval.fields {
                    existing
                        .fields
                        .entry(fk.clone())
                        .and_modify(|ev| *ev = union_type_strings(ev, fv))
                        .or_insert_with(|| fv.clone());
                }
                for (mk, mv) in &cval.methods {
                    existing
                        .methods
                        .entry(mk.clone())
                        .or_insert_with(|| mv.clone());
                }
            })
            .or_insert(cval);
    }

    for (fname, fval) in incoming.functions {
        base.functions.entry(fname).or_insert(fval);
    }

    let pretty = serde_json::to_string_pretty(&base).unwrap_or_else(|_| "{}".to_string());
    fs::write(&target_path, format!("{}\n", pretty))?;
    Ok(base)
}

fn union_type_strings(a: &str, b: &str) -> String {
    let mut parts = BTreeSet::new();
    for src in [a, b] {
        for p in src.split('|') {
            let t = p.trim();
            if !t.is_empty() && t != "any" && t != "unknown" {
                parts.insert(t.to_string());
            }
        }
    }
    if parts.is_empty() {
        "any".to_string()
    } else {
        parts.into_iter().collect::<Vec<_>>().join("|")
    }
}

fn render_snapshot_meta_lua(
    snapshot: &RuntimeSnapshot,
    skip_class_redecl: &BTreeSet<String>,
) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated from team-shared .emmy/runtime-snapshot.json.\n");
    out.push_str("-- Fallback type metadata from CI / shared runtime profiles (no local debug needed).\n\n");

    for (cls_name, cls) in &snapshot.classes {
        if let Some(sf) = &cls.source_file {
            out.push_str(
                &SourceLocation::new(sf, cls.source_line.unwrap_or(1), "lua_class").format_marker(),
            );
            out.push('\n');
        }
        out.push_str("--- (from team runtime snapshot)\n");
        if let Some(sup) = &cls.super_class
            && !skip_class_redecl.contains(cls_name)
        {
            out.push_str(&format!("---@class {} : {}\n", cls_name, sup));
        } else {
            out.push_str(&format!("---@class {}\n", cls_name));
        }
        for (fname, fty) in &cls.fields {
            out.push_str(&format!("---@field {} {}\n", fname, fty));
        }
        let local_var = format!("__emmy_snap_{}", cls_name.replace('.', "_"));
        out.push_str(&format!("local {} = {{}}\n", local_var));

        for (mname, mdesc) in &cls.methods {
            if let Some(sf) = &mdesc.source_file {
                out.push_str(
                    &SourceLocation::new(sf, mdesc.source_line.unwrap_or(1), "lua_method")
                        .format_marker(),
                );
                out.push('\n');
            }
            for p in &mdesc.params {
                out.push_str(&format!("---@param {} {}\n", p.name, p.ty));
            }
            if !mdesc.returns.is_empty() {
                out.push_str(&format!("---@return {}\n", mdesc.returns.join(", ")));
            }
            let sep = if mdesc.is_colon { ":" } else { "." };
            let pnames: Vec<&str> = mdesc.params.iter().map(|p| p.name.as_str()).collect();
            out.push_str(&format!(
                "function {}{}{}({}) end\n",
                local_var,
                sep,
                mname,
                pnames.join(", ")
            ));
        }
        out.push('\n');
    }

    for (gname, gval) in &snapshot.globals {
        if let Some(sf) = &gval.source_file {
            out.push_str(
                &SourceLocation::new(sf, gval.source_line.unwrap_or(1), "lua_class")
                    .format_marker(),
            );
            out.push('\n');
        }
        out.push_str("--- (from team runtime snapshot)\n");
        if !gval.fields.is_empty() {
            out.push_str(&format!("---@class {}\n", gname));
            for (fk, fv) in &gval.fields {
                out.push_str(&format!("---@field {} {}\n", fk, fv));
            }
            out.push_str(&format!("{} = {{}}\n\n", gname));
        } else {
            out.push_str(&format!("---@type {}\n{} = nil\n\n", gval.ty, gname));
        }
    }

    for (fname, fdesc) in &snapshot.functions {
        if fname.contains(':') || fname.contains('.') {
            continue;
        }
        if let Some(sf) = &fdesc.source_file {
            out.push_str(
                &SourceLocation::new(sf, fdesc.source_line.unwrap_or(1), "lua_method")
                    .format_marker(),
            );
            out.push('\n');
        }
        out.push_str("--- (from team runtime snapshot)\n");
        for p in &fdesc.params {
            out.push_str(&format!("---@param {} {}\n", p.name, p.ty));
        }
        if !fdesc.returns.is_empty() {
            out.push_str(&format!("---@return {}\n", fdesc.returns.join(", ")));
        }
        let pnames: Vec<&str> = fdesc.params.iter().map(|p| p.name.as_str()).collect();
        out.push_str(&format!("function {}({}) end\n\n", fname, pnames.join(", ")));
    }

    out
}

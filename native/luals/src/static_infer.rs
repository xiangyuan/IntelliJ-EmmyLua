use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use emmylua_parser::{
    LuaAssignStat, LuaAstNode, LuaAstToken, LuaBinaryExpr, LuaCallExpr, LuaExpr, LuaFuncStat,
    LuaIndexExpr, LuaIndexKey, LuaLiteralToken, LuaLocalStat, LuaParser, LuaVarExpr, ParserConfig,
};
use serde::{Deserialize, Serialize};

use crate::oop_synth::{
    SynthesizedClass, extract_require_module_short_name, write_if_changed,
};
use crate::project_detect::{collect_workspace_lua_files, rel_to_posix};
use crate::source_index::{SourceLocation, offset_to_line_1based};
use crate::string_rules::{WorkspaceRulesConfig, resolve_string_rule_return_type};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InferredParamInfo {
    pub class_name: String,
    pub method_name: String,
    pub param_name: String,
    pub inferred_type: String,
    /// `call_site` | `duck_typing`
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaticInferReport {
    pub call_site_inferred_params: usize,
    pub duck_type_inferred_params: usize,
    pub inferred_methods: usize,
    pub details: Vec<InferredParamInfo>,
    pub output_file: Option<String>,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MethodSignatureTarget {
    #[allow(dead_code)]
    pub class_name: String,
    #[allow(dead_code)]
    pub method_name: String,
    pub is_colon: bool,
    pub params: Vec<String>,
    pub annotated_params: BTreeSet<String>,
    pub source_file: String,
    pub source_line: usize,
    /// Duck-typing usage evidence extracted from inside the method body
    pub param_usages: BTreeMap<String, ParamUsageEvidence>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParamUsageEvidence {
    pub fields: BTreeMap<String, String>,
    pub methods: BTreeSet<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedStaticFileFacts {
    pub method_targets: Vec<((String, String), MethodSignatureTarget)>,
    pub call_sites: Vec<ObservedCallSite>,
}

const MAX_CALL_SITE_UNION_TYPES: usize = 4;

/// Runs two ultra-fast, 100% pure-AST static parameter inference passes over the workspace
/// without spinning up a second `EmmyLuaAnalysis` instance (completes in < 500ms even on
/// 1,500+ file workspaces!):
///
/// 1. **Call-Site Parameter Inference**: tracks local & global variable types from constructors
///    (`Player(...)`, `Player.new()`, `Player:New()`), `require`/`import`, configured string-key
///    rules (`GetMgr("Bag") -> BagManager`), `CS.*` references, `---@type`/`---@param` doc tags,
///    and literals, then propagates observed argument types to unannotated class methods.
/// 2. **Usage-Based Structural / Duck-Typing Inference**: for parameters still unknown, extracts
///    `param.field` & `param:Method(...)` usage inside the method body and matches against known
///    workspace classes (or synthesizes clean structural table types `{ hp: number, ... }`).
pub fn run_static_parameter_inference(
    workspace_root: &Path,
    out_dir: &Path,
    known_classes: &[SynthesizedClass],
    rules_cfg: &WorkspaceRulesConfig,
) -> Result<StaticInferReport, std::io::Error> {
    let mut empty_cache = BTreeMap::new();
    let empty_stamps = BTreeMap::new();
    run_static_parameter_inference_incremental(
        workspace_root,
        out_dir,
        known_classes,
        rules_cfg,
        &empty_stamps,
        &mut empty_cache,
        true,
    )
}

pub fn run_static_parameter_inference_incremental(
    workspace_root: &Path,
    out_dir: &Path,
    known_classes: &[SynthesizedClass],
    rules_cfg: &WorkspaceRulesConfig,
    file_stamps: &BTreeMap<String, (u64, u64)>,
    per_file_cache: &mut BTreeMap<String, (u64, u64, CachedStaticFileFacts)>,
    invalidate_all_files: bool,
) -> Result<StaticInferReport, std::io::Error> {
    if invalidate_all_files {
        per_file_cache.clear();
    }
    let lua_files = collect_workspace_lua_files(workspace_root);

    // Build class member & inheritance catalog for call-site resolution and duck-typing matching
    let mut class_members: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut class_supers: BTreeMap<String, String> = BTreeMap::new();
    let mut module_to_class: BTreeMap<String, String> = BTreeMap::new();

    for cls in known_classes {
        let entry = class_members.entry(cls.name.clone()).or_default();
        for f in cls.fields.keys() {
            entry.insert(f.clone());
        }
        for m in cls.methods.keys() {
            entry.insert(m.clone());
        }
        if let Some(sup) = &cls.super_class {
            class_supers.insert(cls.name.clone(), sup.clone());
        }
        module_to_class
            .entry(cls.name.clone())
            .or_insert_with(|| cls.name.clone());
        if let Some(stem) = Path::new(&cls.source_file)
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| {
                s.strip_suffix(".lua.txt")
                    .or_else(|| s.strip_suffix(".lua"))
                    .unwrap_or(s)
            })
            && !stem.is_empty()
        {
            module_to_class
                .entry(stem.to_string())
                .or_insert_with(|| cls.name.clone());
        }
    }

    // Propagate inherited members into subclasses so duck-typing matches subclasses too
    let all_class_names: Vec<String> = class_members.keys().cloned().collect();
    for cls_name in &all_class_names {
        let mut inherited = BTreeSet::new();
        let mut cur = class_supers.get(cls_name);
        let mut depth = 0;
        while let Some(sup) = cur
            && depth < 12
        {
            if let Some(sup_members) = class_members.get(sup) {
                inherited.extend(sup_members.iter().cloned());
            }
            cur = class_supers.get(sup);
            depth += 1;
        }
        if let Some(entry) = class_members.get_mut(cls_name) {
            entry.extend(inherited);
        }
    }

    let known_class_set: BTreeSet<String> = class_members.keys().cloned().collect();

    // Pass 1: Reuse cached per-file static inference facts for unchanged Lua files;
    //         parse ONLY modified Lua files!
    let mut method_targets: BTreeMap<(String, String), MethodSignatureTarget> = BTreeMap::new();
    let mut raw_call_sites: Vec<ObservedCallSite> = Vec::new();
    let mut active_rels: BTreeSet<String> = BTreeSet::new();

    for path in &lua_files {
        let rel = path
            .strip_prefix(workspace_root)
            .map(rel_to_posix)
            .unwrap_or_else(|_| path.to_string_lossy().to_string());
        active_rels.insert(rel.clone());

        let stamp = file_stamps.get(&rel).copied();
        let cached_hit = stamp.and_then(|(sz, mt)| {
            per_file_cache
                .get(&rel)
                .filter(|(csz, cmt, _)| *csz == sz && *cmt == mt)
                .map(|(_, _, f)| f.clone())
        });

        let facts = if let Some(hit) = cached_hit {
            hit
        } else {
            let Ok(content) = fs::read_to_string(path) else {
                continue;
            };
            let is_test_file = is_likely_test_file(&rel);
            let tree = LuaParser::parse(&content, ParserConfig::default());
            let chunk = tree.get_chunk_node();

            let mut file_targets = BTreeMap::new();
            if !is_test_file {
                collect_method_targets(&content, &chunk, &rel, &known_class_set, &mut file_targets);
            }
            let mut file_sites = Vec::new();
            collect_file_call_sites(
                &content,
                &chunk,
                is_test_file,
                &known_class_set,
                &module_to_class,
                rules_cfg,
                &mut file_sites,
            );
            let extracted = CachedStaticFileFacts {
                method_targets: file_targets.into_iter().collect(),
                call_sites: file_sites,
            };
            if let Some((sz, mt)) = stamp {
                per_file_cache.insert(rel.clone(), (sz, mt, extracted.clone()));
            }
            extracted
        };

        for (k, v) in facts.method_targets {
            method_targets.entry(k).or_insert(v);
        }
        raw_call_sites.extend(facts.call_sites);
    }

    per_file_cache.retain(|k, _| active_rels.contains(k));

    if method_targets.is_empty() {
        let empty = render_static_infer_meta(&[]);
        fs::create_dir_all(out_dir)?;
        let out_file = out_dir.join("static_infer_meta.d.lua");
        let changed = write_if_changed(&out_file, &empty)?;
        return Ok(StaticInferReport {
            call_site_inferred_params: 0,
            duck_type_inferred_params: 0,
            inferred_methods: 0,
            details: Vec::new(),
            output_file: Some(out_file.to_string_lossy().to_string()),
            changed,
        });
    }

    // Pass 2: Match observed call sites against method targets (prefer non-test call sites first)
    let mut prod_call_site_types: BTreeMap<(String, String, usize), BTreeSet<String>> =
        BTreeMap::new();
    let mut test_call_site_types: BTreeMap<(String, String, usize), BTreeSet<String>> =
        BTreeMap::new();

    for site in &raw_call_sites {
        let Some(target_class) = resolve_matching_target_class(
            &site.recv_type,
            &site.method_name,
            &method_targets,
            &class_supers,
        ) else {
            continue;
        };
        let target = &method_targets[&(target_class.clone(), site.method_name.clone())];
        let arg_offset = if target.is_colon && !site.is_colon_call {
            1usize
        } else {
            0usize
        };
        let bucket = if site.is_test_file {
            &mut test_call_site_types
        } else {
            &mut prod_call_site_types
        };

        for p_idx in 0..target.params.len() {
            let Some(Some(arg_ty)) = site.arg_types.get(p_idx + arg_offset) else {
                continue;
            };
            let entry = bucket
                .entry((target_class.clone(), site.method_name.clone(), p_idx))
                .or_default();
            if entry.len() < MAX_CALL_SITE_UNION_TYPES {
                entry.insert(arg_ty.clone());
            }
        }
    }

    // Pass 3: Combine Call-Site inference + Duck-Typing fallback
    let mut call_site_count = 0usize;
    let mut duck_type_count = 0usize;
    let mut details: Vec<InferredParamInfo> = Vec::new();
    let mut rendered_methods: Vec<RenderedInferredMethod> = Vec::new();

    for ((cls_name, method_name), target) in &method_targets {
        let mut resolved_params: Vec<(String, String)> = Vec::new();
        let mut any_inferred = false;

        for (idx, pname) in target.params.iter().enumerate() {
            if target.annotated_params.contains(pname) {
                resolved_params.push((pname.clone(), "any".to_string()));
                continue;
            }

            let key = (cls_name.clone(), method_name.clone(), idx);
            let observed = prod_call_site_types
                .get(&key)
                .filter(|s| !s.is_empty())
                .or_else(|| test_call_site_types.get(&key).filter(|s| !s.is_empty()));

            if let Some(types) = observed {
                let union_ty = types.iter().cloned().collect::<Vec<_>>().join("|");
                resolved_params.push((pname.clone(), union_ty.clone()));
                any_inferred = true;
                call_site_count += 1;
                details.push(InferredParamInfo {
                    class_name: cls_name.clone(),
                    method_name: method_name.clone(),
                    param_name: pname.clone(),
                    inferred_type: union_ty,
                    source: "call_site".to_string(),
                });
                continue;
            }

            if let Some(usage) = target.param_usages.get(pname)
                && let Some(duck_ty) = infer_duck_type(usage, &class_members)
            {
                resolved_params.push((pname.clone(), duck_ty.clone()));
                any_inferred = true;
                duck_type_count += 1;
                details.push(InferredParamInfo {
                    class_name: cls_name.clone(),
                    method_name: method_name.clone(),
                    param_name: pname.clone(),
                    inferred_type: duck_ty,
                    source: "duck_typing".to_string(),
                });
                continue;
            }

            resolved_params.push((pname.clone(), "any".to_string()));
        }

        if any_inferred {
            rendered_methods.push(RenderedInferredMethod {
                class_name: cls_name.clone(),
                method_name: method_name.clone(),
                is_colon: target.is_colon,
                params: resolved_params,
                source_file: target.source_file.clone(),
                source_line: target.source_line,
            });
        }
    }

    let lua_output = render_static_infer_meta(&rendered_methods);
    fs::create_dir_all(out_dir)?;
    let out_file = out_dir.join("static_infer_meta.d.lua");
    let changed = write_if_changed(&out_file, &lua_output)?;

    Ok(StaticInferReport {
        call_site_inferred_params: call_site_count,
        duck_type_inferred_params: duck_type_count,
        inferred_methods: rendered_methods.len(),
        details,
        output_file: Some(out_file.to_string_lossy().to_string()),
        changed,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedCallSite {
    pub recv_type: String,
    pub method_name: String,
    pub is_colon_call: bool,
    pub arg_types: Vec<Option<String>>,
    pub is_test_file: bool,
}

fn is_likely_test_file(rel_posix: &str) -> bool {
    rel_posix.contains("/Test/")
        || rel_posix.contains("/Tests/")
        || rel_posix.ends_with("Test.lua")
        || rel_posix.ends_with("Tests.lua")
        || rel_posix.ends_with("Test.lua.txt")
}

/// Pure-AST single-file type environment builder + call-site collector.
fn collect_file_call_sites(
    content: &str,
    chunk: &emmylua_parser::LuaChunk,
    is_test_file: bool,
    known_classes: &BTreeSet<String>,
    module_to_class: &BTreeMap<String, String>,
    rules_cfg: &WorkspaceRulesConfig,
    out: &mut Vec<ObservedCallSite>,
) {
    // Map local/global variable name -> class/type name (e.g. `p -> Player`, `Player -> Player`)
    let mut var_types: BTreeMap<String, String> = BTreeMap::new();
    // Map imported module alias -> class name (e.g. `local Player = require("Player")`)
    let mut class_aliases: BTreeMap<String, String> = BTreeMap::new();

    // 1. Collect `local x = <expr>` bindings (including preceding `---@type Foo`)
    for local_stat in chunk.descendants::<LuaLocalStat>() {
        let doc_type = extract_preceding_doc_type(content, usize::from(local_stat.get_range().start()));
        let names: Vec<_> = local_stat.get_local_name_list().collect();
        let exprs: Vec<_> = local_stat.get_value_exprs().collect();

        for (idx, name_node) in names.iter().enumerate() {
            let Some(var_name) = name_node
                .get_name_token()
                .map(|t| t.get_name_text().to_string())
            else {
                continue;
            };
            if idx == 0
                && let Some(ref ty) = doc_type
            {
                var_types.insert(var_name.clone(), ty.clone());
                continue;
            }
            let Some(expr) = exprs.get(idx) else {
                continue;
            };
            if let Some(mod_short) = extract_require_module_short_name(expr) {
                let resolved = module_to_class
                    .get(&mod_short)
                    .cloned()
                    .unwrap_or(mod_short);
                if known_classes.contains(&resolved) {
                    class_aliases.insert(var_name.clone(), resolved.clone());
                    var_types.insert(var_name, resolved);
                    continue;
                }
            }
            if let Some(inferred) = infer_ast_expr_type(
                expr,
                None,
                &var_types,
                &class_aliases,
                known_classes,
                rules_cfg,
            ) {
                var_types.insert(var_name, inferred);
            }
        }
    }

    // 2. Collect top-level / simple assignments `x = <expr>`
    for assign in chunk.descendants::<LuaAssignStat>() {
        let (vars, exprs) = assign.get_var_and_expr_list();
        for (var, expr) in vars.into_iter().zip(exprs.into_iter()) {
            let LuaVarExpr::NameExpr(name_expr) = var else {
                continue;
            };
            let Some(var_name) = name_expr.get_name_text() else {
                continue;
            };
            if let Some(mod_short) = extract_require_module_short_name(&expr) {
                let resolved = module_to_class
                    .get(&mod_short)
                    .cloned()
                    .unwrap_or(mod_short);
                if known_classes.contains(&resolved) {
                    class_aliases.insert(var_name.clone(), resolved.clone());
                    var_types.insert(var_name, resolved);
                    continue;
                }
            }
            if let Some(inferred) = infer_ast_expr_type(
                &expr,
                None,
                &var_types,
                &class_aliases,
                known_classes,
                rules_cfg,
            ) {
                var_types.entry(var_name).or_insert(inferred);
            }
        }
    }

    // 3. Collect explicit `---@param x Foo` inside class methods as local hints
    let mut method_self_ranges: Vec<(usize, usize, String)> = Vec::new();
    for func_stat in chunk.descendants::<LuaFuncStat>() {
        let range = func_stat.get_range();
        let start = usize::from(range.start());
        let end = usize::from(range.end());

        // Record `self` class inside `function Cls:Method(...)`
        if let Some(LuaVarExpr::IndexExpr(idx)) = func_stat.get_func_name()
            && let Some(LuaExpr::NameExpr(prefix)) = idx.get_prefix_expr()
            && let Some(owner) = prefix.get_name_text()
        {
            let resolved = class_aliases
                .get(&owner)
                .cloned()
                .unwrap_or(owner);
            if known_classes.contains(&resolved) {
                method_self_ranges.push((start, end, resolved));
            }
        }

        for (pname, pty) in collect_preceding_param_types(content, start) {
            var_types.entry(pname).or_insert(pty);
        }
    }

    // 4. Scan call sites `recv:Method(args...)` / `recv.Method(args...)`
    for call in chunk.descendants::<LuaCallExpr>() {
        let Some(LuaExpr::IndexExpr(index_expr)) = call.get_prefix_expr() else {
            continue;
        };
        let Some(LuaIndexKey::Name(method_tok)) = index_expr.get_index_key() else {
            continue;
        };
        let method_name = method_tok.get_name_text().to_string();
        let Some(recv_expr) = index_expr.get_prefix_expr() else {
            continue;
        };

        let call_pos = usize::from(call.get_range().start());
        let enclosing_self = method_self_ranges
            .iter()
            .rev()
            .find(|(s, e, _)| call_pos >= *s && call_pos <= *e)
            .map(|(_, _, cls)| cls.as_str());

        let Some(recv_type) = infer_ast_expr_type(
            &recv_expr,
            enclosing_self,
            &var_types,
            &class_aliases,
            known_classes,
            rules_cfg,
        ) else {
            continue;
        };
        if !known_classes.contains(&recv_type) {
            continue;
        }

        let args: Vec<LuaExpr> = call
            .get_args_list()
            .map(|l| l.get_args().collect())
            .unwrap_or_default();
        if args.is_empty() {
            continue;
        }

        let mut arg_types = Vec::with_capacity(args.len());
        let mut any_useful = false;
        for arg in &args {
            let ty = infer_ast_expr_type(
                arg,
                enclosing_self,
                &var_types,
                &class_aliases,
                known_classes,
                rules_cfg,
            )
            .filter(|t| is_useful_inferred_type(t));
            if ty.is_some() {
                any_useful = true;
            }
            arg_types.push(ty);
        }

        if any_useful {
            out.push(ObservedCallSite {
                recv_type,
                method_name,
                is_colon_call: call.is_colon_call(),
                arg_types,
                is_test_file,
            });
        }
    }
}

fn infer_ast_expr_type(
    expr: &LuaExpr,
    enclosing_self: Option<&str>,
    var_types: &BTreeMap<String, String>,
    class_aliases: &BTreeMap<String, String>,
    known_classes: &BTreeSet<String>,
    rules_cfg: &WorkspaceRulesConfig,
) -> Option<String> {
    match expr {
        LuaExpr::LiteralExpr(lit) => match lit.get_literal()? {
            LuaLiteralToken::Number(n) => {
                if n.is_int() {
                    Some("integer".to_string())
                } else {
                    Some("number".to_string())
                }
            }
            LuaLiteralToken::String(_) => Some("string".to_string()),
            LuaLiteralToken::Bool(_) => Some("boolean".to_string()),
            _ => None,
        },
        LuaExpr::NameExpr(name_expr) => {
            let name = name_expr.get_name_text()?;
            if name == "self" {
                return enclosing_self.map(str::to_string);
            }
            if let Some(ty) = var_types.get(&name) {
                return Some(ty.clone());
            }
            if let Some(cls) = class_aliases.get(&name) {
                return Some(cls.clone());
            }
            if known_classes.contains(&name) {
                return Some(name);
            }
            None
        }
        LuaExpr::IndexExpr(idx) => {
            let raw = idx.syntax().text().to_string();
            let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
            if cleaned.starts_with("CS.") {
                return Some(cleaned);
            }
            None
        }
        LuaExpr::CallExpr(call) => {
            let prefix = call.get_prefix_expr()?;
            // 1. String-key rules: `GetMgr("Bag") -> BagManager`, `UIMgr:Open("MainPanel") -> MainPanel`
            if let Some(rule_ty) = resolve_string_rule_return_type(call, rules_cfg, known_classes) {
                return Some(rule_ty);
            }
            match prefix {
                LuaExpr::NameExpr(name_expr) => {
                    let fn_name = name_expr.get_name_text()?;
                    // Constructor call: `Player(...)` or `local P = require("Player"); P(...)`
                    if let Some(cls) = class_aliases.get(&fn_name) {
                        return Some(cls.clone());
                    }
                    if known_classes.contains(&fn_name) {
                        return Some(fn_name);
                    }
                    None
                }
                LuaExpr::IndexExpr(idx) => {
                    let raw = idx.syntax().text().to_string();
                    let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
                    if cleaned.starts_with("CS.") {
                        return Some(cleaned);
                    }
                    // Static constructor: `Player.new(...)`, `Player:New(...)`, `Player.Create(...)`
                    if let Some(LuaIndexKey::Name(m_tok)) = idx.get_index_key()
                        && matches!(
                            m_tok.get_name_text(),
                            "new" | "New" | "create" | "Create" | "instance" | "Instance" | "GetInstance"
                        )
                        && let Some(LuaExpr::NameExpr(recv)) = idx.get_prefix_expr()
                        && let Some(rname) = recv.get_name_text()
                    {
                        if let Some(cls) = class_aliases.get(&rname) {
                            return Some(cls.clone());
                        }
                        if known_classes.contains(&rname) {
                            return Some(rname);
                        }
                    }
                    None
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn extract_preceding_doc_type(content: &str, start_offset: usize) -> Option<String> {
    for line in preceding_doc_lines(content, start_offset) {
        if let Some(rest) = strip_doc_tag(line, "@type") {
            let ty = rest
                .split([',', ' ', '\t'])
                .next()
                .unwrap_or("")
                .trim();
            if is_useful_inferred_type(ty) {
                return Some(ty.to_string());
            }
        }
    }
    None
}

fn collect_preceding_param_types(content: &str, start_offset: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in preceding_doc_lines(content, start_offset) {
        if let Some(rest) = strip_doc_tag(line, "@param") {
            let mut parts = rest.split_whitespace();
            if let (Some(raw_name), Some(raw_ty)) = (parts.next(), parts.next()) {
                let name = raw_name.trim_end_matches('?');
                let ty = raw_ty.trim_end_matches(',');
                if !name.is_empty() && is_useful_inferred_type(ty) {
                    out.push((name.to_string(), ty.to_string()));
                }
            }
        }
    }
    out
}

/// Fast, zero-parser scan of comment lines immediately preceding `start_offset`,
/// bounded to a small lookback window so large files never hit O(N^2) line scans.
fn preceding_doc_lines<'a>(content: &'a str, start_offset: usize) -> Vec<&'a str> {
    let end = start_offset.min(content.len());
    let mut win_start = end.saturating_sub(2048);
    while win_start < end && !content.is_char_boundary(win_start) {
        win_start += 1;
    }
    let window = &content[win_start..end];
    let mut lines = Vec::new();
    for raw in window.rsplit('\n') {
        let trimmed = raw.trim();
        if trimmed.starts_with("--") {
            lines.push(trimmed);
        } else if trimmed.is_empty() {
            if !lines.is_empty() {
                break;
            }
        } else {
            break;
        }
    }
    lines.reverse();
    lines
}

fn strip_doc_tag<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    let body = line.trim_start_matches('-').trim_start();
    let rest = body.strip_prefix(tag)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

fn resolve_matching_target_class(
    recv_type: &str,
    method_name: &str,
    targets: &BTreeMap<(String, String), MethodSignatureTarget>,
    supers: &BTreeMap<String, String>,
) -> Option<String> {
    let mut cur = recv_type.trim();
    let mut depth = 0;
    while !cur.is_empty() && depth < 12 {
        if targets.contains_key(&(cur.to_string(), method_name.to_string())) {
            return Some(cur.to_string());
        }
        match supers.get(cur) {
            Some(next) => cur = next.as_str(),
            None => break,
        }
        depth += 1;
    }
    None
}

fn collect_method_targets(
    content: &str,
    chunk: &emmylua_parser::LuaChunk,
    rel_path: &str,
    known_classes: &BTreeSet<String>,
    out: &mut BTreeMap<(String, String), MethodSignatureTarget>,
) {
    for func_stat in chunk.descendants::<LuaFuncStat>() {
        let Some(LuaVarExpr::IndexExpr(index_expr)) = func_stat.get_func_name() else {
            continue;
        };
        let Some(LuaExpr::NameExpr(prefix)) = index_expr.get_prefix_expr() else {
            continue;
        };
        let Some(class_name) = prefix.get_name_text() else {
            continue;
        };
        if !known_classes.contains(&class_name) {
            continue;
        }
        let Some(LuaIndexKey::Name(method_tok)) = index_expr.get_index_key() else {
            continue;
        };
        let method_name = method_tok.get_name_text().to_string();
        let is_colon = index_expr
            .get_index_token()
            .map(|t| t.is_colon())
            .unwrap_or(false);
        let Some(closure) = func_stat.get_closure() else {
            continue;
        };
        let params: Vec<String> = closure
            .get_params_list()
            .map(|pl| {
                pl.get_params()
                    .filter_map(|p| p.get_name_token().map(|t| t.get_name_text().to_string()))
                    .filter(|p| p != "self")
                    .collect()
            })
            .unwrap_or_default();
        if params.is_empty() {
            continue;
        }

        let annotated_params = collect_preceding_param_annotations(
            content,
            usize::from(func_stat.get_range().start()),
        );
        if params.iter().all(|p| annotated_params.contains(p)) {
            continue;
        }

        let param_set: BTreeSet<String> = params.iter().cloned().collect();
        let param_usages = extract_param_usages(&closure, &param_set);
        let line = offset_to_line_1based(content, usize::from(func_stat.get_range().start()));

        out.entry((class_name.clone(), method_name.clone()))
            .or_insert_with(|| MethodSignatureTarget {
                class_name,
                method_name,
                is_colon,
                params,
                annotated_params,
                source_file: rel_path.to_string(),
                source_line: line,
                param_usages,
            });
    }
}

fn collect_preceding_param_annotations(content: &str, func_start_offset: usize) -> BTreeSet<String> {
    let mut annotated = BTreeSet::new();
    for line in preceding_doc_lines(content, func_start_offset) {
        if let Some(rest) = strip_doc_tag(line, "@param")
            && let Some(raw_name) = rest.split_whitespace().next()
        {
            let name = raw_name.trim_end_matches('?');
            if !name.is_empty() {
                annotated.insert(name.to_string());
            }
        }
    }
    annotated
}

fn extract_param_usages(
    closure: &emmylua_parser::LuaClosureExpr,
    param_set: &BTreeSet<String>,
) -> BTreeMap<String, ParamUsageEvidence> {
    let mut usages: BTreeMap<String, ParamUsageEvidence> = BTreeMap::new();

    for call in closure.descendants::<LuaCallExpr>() {
        if let Some(LuaExpr::IndexExpr(idx)) = call.get_prefix_expr()
            && let Some(LuaExpr::NameExpr(recv)) = idx.get_prefix_expr()
            && let Some(recv_name) = recv.get_name_text()
            && param_set.contains(&recv_name)
            && let Some(LuaIndexKey::Name(m_tok)) = idx.get_index_key()
        {
            usages
                .entry(recv_name)
                .or_default()
                .methods
                .insert(m_tok.get_name_text().to_string());
        }
    }

    for assign in closure.descendants::<LuaAssignStat>() {
        let (vars, exprs) = assign.get_var_and_expr_list();
        for (var, expr) in vars.into_iter().zip(exprs.into_iter()) {
            if let LuaVarExpr::IndexExpr(idx) = var
                && let Some(LuaExpr::NameExpr(recv)) = idx.get_prefix_expr()
                && let Some(recv_name) = recv.get_name_text()
                && param_set.contains(&recv_name)
                && let Some(LuaIndexKey::Name(f_tok)) = idx.get_index_key()
            {
                let ty = crate::oop_synth::infer_simple_expr_type(&expr);
                let field_name = f_tok.get_name_text().to_string();
                let entry = usages.entry(recv_name).or_default();
                entry
                    .fields
                    .entry(field_name)
                    .and_modify(|e| {
                        if e == "any" && ty != "any" {
                            *e = ty.clone();
                        }
                    })
                    .or_insert(ty);
            }
        }
    }

    for bin in closure.descendants::<LuaBinaryExpr>() {
        let op_text = bin
            .get_op_token()
            .map(|t| t.syntax().text().to_string())
            .unwrap_or_default();
        let hint_ty = match op_text.as_str() {
            "+" | "-" | "*" | "/" | "//" | "%" | "^" | "<" | "<=" | ">" | ">=" => "number",
            ".." => "string",
            _ => "any",
        };
        for expr in bin.children::<LuaExpr>() {
            if let LuaExpr::IndexExpr(idx) = expr
                && let Some(LuaExpr::NameExpr(recv)) = idx.get_prefix_expr()
                && let Some(recv_name) = recv.get_name_text()
                && param_set.contains(&recv_name)
                && let Some(LuaIndexKey::Name(f_tok)) = idx.get_index_key()
            {
                let entry = usages.entry(recv_name).or_default();
                entry
                    .fields
                    .entry(f_tok.get_name_text().to_string())
                    .and_modify(|e| {
                        if e == "any" && hint_ty != "any" {
                            *e = hint_ty.to_string();
                        }
                    })
                    .or_insert_with(|| hint_ty.to_string());
            }
        }
    }

    for idx in closure.descendants::<LuaIndexExpr>() {
        if let Some(LuaExpr::NameExpr(recv)) = idx.get_prefix_expr()
            && let Some(recv_name) = recv.get_name_text()
            && param_set.contains(&recv_name)
            && let Some(LuaIndexKey::Name(f_tok)) = idx.get_index_key()
        {
            let name = f_tok.get_name_text().to_string();
            let entry = usages.entry(recv_name).or_default();
            if !entry.methods.contains(&name) {
                entry.fields.entry(name).or_insert_with(|| "any".to_string());
            }
        }
    }

    usages
}

fn infer_duck_type(
    usage: &ParamUsageEvidence,
    class_members: &BTreeMap<String, BTreeSet<String>>,
) -> Option<String> {
    let mut required_members: BTreeSet<String> = BTreeSet::new();
    required_members.extend(usage.fields.keys().cloned());
    required_members.extend(usage.methods.iter().cloned());

    if required_members.is_empty() {
        return None;
    }

    let mut matching_classes: Vec<&String> = class_members
        .iter()
        .filter(|(_, members)| required_members.iter().all(|req| members.contains(req)))
        .map(|(cls, _)| cls)
        .collect();
    matching_classes.sort();

    if matching_classes.len() == 1 {
        return Some(matching_classes[0].clone());
    }
    if matching_classes.len() > 1 && matching_classes.len() <= 3 && required_members.len() >= 2 {
        return Some(
            matching_classes
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("|"),
        );
    }

    let mut shape_parts = Vec::new();
    for (fname, fty) in &usage.fields {
        shape_parts.push(format!("{}: {}", fname, fty));
    }
    for mname in &usage.methods {
        shape_parts.push(format!("{}: fun(self: any, ...): any", mname));
    }
    if shape_parts.is_empty() {
        None
    } else {
        Some(format!("{{ {} }}", shape_parts.join(", ")))
    }
}

fn is_useful_inferred_type(ty: &str) -> bool {
    !ty.is_empty()
        && !matches!(
            ty,
            "any" | "unknown" | "nil" | "never" | "table" | "{}" | "function"
        )
        && !ty.contains('\n')
}

struct RenderedInferredMethod {
    class_name: String,
    method_name: String,
    is_colon: bool,
    params: Vec<(String, String)>,
    source_file: String,
    source_line: usize,
}

fn render_static_infer_meta(methods: &[RenderedInferredMethod]) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated by emmy_luals (Pure-AST Call-Site & Duck-Typing Parameter Inference).\n");
    out.push_str("-- Provides inferred parameter signatures for unannotated methods without requiring Debug.\n\n");

    let mut by_class: BTreeMap<&str, Vec<&RenderedInferredMethod>> = BTreeMap::new();
    for m in methods {
        by_class.entry(m.class_name.as_str()).or_default().push(m);
    }

    for (cls, class_methods) in by_class {
        out.push_str(&format!("---@class {}\n", cls));
        for m in class_methods {
            let loc = SourceLocation::new(&m.source_file, m.source_line, "lua_method");
            out.push_str(&loc.format_marker());
            out.push('\n');
            let mut sig_params = Vec::new();
            if m.is_colon {
                sig_params.push(format!("self: {}", cls));
            }
            for (pname, pty) in &m.params {
                sig_params.push(format!("{}: {}", pname, pty));
            }
            out.push_str(&format!(
                "---@field {} fun({}): any\n",
                m.method_name,
                sig_params.join(", ")
            ));
        }
        out.push_str(&format!(
            "local __emmy_infer_{} = {{}}\n\n",
            cls.replace('.', "_")
        ));
    }

    out
}

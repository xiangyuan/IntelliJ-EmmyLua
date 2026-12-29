use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use emmylua_parser::{
    LuaAssignStat, LuaAstNode, LuaCallExpr, LuaDocTagClass, LuaExpr, LuaFuncStat,
    LuaIndexKey, LuaLiteralToken, LuaLocalStat, LuaParser, LuaVarExpr, ParserConfig,
};
use serde::{Deserialize, Serialize};

use crate::project_detect::{DEFAULT_OOP_FACTORIES, collect_workspace_lua_files, rel_to_posix};
use crate::source_index::{SourceIndex, SourceLocation, offset_to_line_1based};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OopSynthConfig {
    pub factory_names: Vec<String>,
    pub default_ctor_names: Vec<String>,
}

impl Default for OopSynthConfig {
    fn default() -> Self {
        Self {
            factory_names: DEFAULT_OOP_FACTORIES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            default_ctor_names: vec![
                "ctor".to_string(),
                "__init".to_string(),
                "init".to_string(),
                "new".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthesizedField {
    pub name: String,
    pub ty: String,
    pub source_file: String,
    pub source_line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthesizedMethod {
    pub name: String,
    pub is_colon: bool,
    pub params: Vec<String>,
    pub source_file: String,
    pub source_line: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SynthesizedClass {
    pub name: String,
    pub super_class: Option<String>,
    pub factory_used: Option<String>,
    pub ctor_name: Option<String>,
    pub fields: BTreeMap<String, String>,
    #[serde(default)]
    pub field_locations: BTreeMap<String, SourceLocation>,
    #[serde(default)]
    pub methods: BTreeMap<String, SynthesizedMethod>,
    pub source_file: String,
    #[serde(default = "default_line_one")]
    pub source_line: usize,
    pub is_global_var: bool,
    #[serde(default)]
    pub has_explicit_annotation: bool,
}

fn default_line_one() -> usize {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OopSynthReport {
    pub scanned_files: usize,
    pub explicit_annotated_classes: usize,
    pub synthesized_classes: Vec<SynthesizedClass>,
    pub detected_factories: Vec<String>,
    pub cross_file_merged_members: usize,
    #[serde(default)]
    pub explicit_class_fields: BTreeMap<String, BTreeSet<String>>,
    pub output_file: Option<String>,
    pub changed: bool,
}

/// Serializable per-file OOP extraction summary enabling sub-200ms incremental
/// `sync-meta` when only 1-2 Lua files are modified in a 1,500+ file workspace.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedFuncDef {
    pub owner_var: String,
    pub method_name: String,
    pub is_colon: bool,
    pub params: Vec<String>,
    pub line: usize,
    pub self_fields: Vec<(String, String, usize)>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedAssignMember {
    pub owner_var: String,
    pub field_name: String,
    pub is_closure: bool,
    pub is_colon: bool,
    pub params: Vec<String>,
    pub inferred_ty: String,
    pub line: usize,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedOopFileFacts {
    pub rel_path: String,
    pub explicit_classes: Vec<(String, usize)>,
    #[serde(default)]
    pub explicit_class_supers: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub explicit_class_fields: BTreeMap<String, Vec<String>>,
    pub declared_classes: Vec<SynthesizedClass>,
    pub detected_factories: Vec<String>,
    pub module_classes: Vec<(String, String)>,
    pub require_aliases: BTreeMap<String, String>,
    pub var_to_class: BTreeMap<String, String>,
    pub func_defs: Vec<CachedFuncDef>,
    pub assign_members: Vec<CachedAssignMember>,
}

pub fn synthesize_workspace_oop(
    workspace_root: &Path,
    out_dir: &Path,
    config: &OopSynthConfig,
) -> Result<OopSynthReport, std::io::Error> {
    let mut source_index = SourceIndex::default();
    synthesize_workspace_oop_with_index(workspace_root, out_dir, config, &mut source_index)
}

pub fn synthesize_workspace_oop_with_index(
    workspace_root: &Path,
    out_dir: &Path,
    config: &OopSynthConfig,
    source_index: &mut SourceIndex,
) -> Result<OopSynthReport, std::io::Error> {
    let mut empty_cache = BTreeMap::new();
    let empty_stamps = BTreeMap::new();
    synthesize_workspace_oop_incremental(
        workspace_root,
        out_dir,
        config,
        source_index,
        &empty_stamps,
        &mut empty_cache,
    )
}

pub fn synthesize_workspace_oop_incremental(
    workspace_root: &Path,
    out_dir: &Path,
    config: &OopSynthConfig,
    source_index: &mut SourceIndex,
    file_stamps: &BTreeMap<String, (u64, u64)>,
    per_file_cache: &mut BTreeMap<String, (u64, u64, CachedOopFileFacts)>,
) -> Result<OopSynthReport, std::io::Error> {
    let files = collect_workspace_lua_files(workspace_root);
    let mut explicit_classes = BTreeSet::new();
    let mut explicit_class_fields: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut all_classes: BTreeMap<String, SynthesizedClass> = BTreeMap::new();
    let mut detected_factories = BTreeSet::new();
    let mut factory_ctor_votes: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut module_to_class: BTreeMap<String, String> = BTreeMap::new();
    let mut active_rels: BTreeSet<String> = BTreeSet::new();
    let mut ordered_facts: Vec<CachedOopFileFacts> = Vec::with_capacity(files.len());

    // PASS 1: Reuse cached per-file OOP facts for unchanged files; parse ONLY changed files!
    for path in &files {
        let rel = path
            .strip_prefix(workspace_root)
            .map(rel_to_posix)
            .unwrap_or_else(|_| path.to_string_lossy().to_string());
        active_rels.insert(rel.clone());
        register_module_paths(&rel, source_index);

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
            let extracted = extract_oop_file_facts(&content, &rel, config);
            if let Some((sz, mt)) = stamp {
                per_file_cache.insert(rel.clone(), (sz, mt, extracted.clone()));
            }
            extracted
        };

        for (name, line) in &facts.explicit_classes {
            explicit_classes.insert(name.clone());
            all_classes
                .entry(name.clone())
                .or_insert_with(|| SynthesizedClass {
                    name: name.clone(),
                    super_class: None,
                    factory_used: None,
                    ctor_name: None,
                    fields: BTreeMap::new(),
                    field_locations: BTreeMap::new(),
                    methods: BTreeMap::new(),
                    source_file: facts.rel_path.clone(),
                    source_line: *line,
                    is_global_var: false,
                    has_explicit_annotation: true,
                })
                .has_explicit_annotation = true;
        }
        for (cls, fnames) in &facts.explicit_class_fields {
            explicit_class_fields
                .entry(cls.clone())
                .or_default()
                .extend(fnames.iter().cloned());
        }
        for (sub_cls, supers) in &facts.explicit_class_supers {
            for sup in supers {
                source_index.register_class_inheritance(sub_cls, sup);
            }
        }
        for f in &facts.detected_factories {
            detected_factories.insert(f.clone());
        }
        for (mod_k, cls_n) in &facts.module_classes {
            module_to_class
                .entry(mod_k.clone())
                .or_insert_with(|| cls_n.clone());
        }
        for decl in &facts.declared_classes {
            merge_synthesized_class(&mut all_classes, decl.clone(), &facts.rel_path);
        }
        ordered_facts.push(facts);
    }

    // Prune deleted files from per-file cache
    per_file_cache.retain(|k, _| active_rels.contains(k));

    // PASS 2: Fast in-memory cross-file aggregation from CachedOopFileFacts (0 parsing!)
    let mut cross_file_merged_members = 0usize;
    let known_class_names: BTreeSet<String> = all_classes.keys().cloned().collect();

    for facts in &ordered_facts {
        cross_file_merged_members += apply_oop_file_members_across_files(
            facts,
            &known_class_names,
            &module_to_class,
            config,
            &mut all_classes,
            &mut factory_ctor_votes,
        );
    }

    // Populate SourceIndex with every discovered class, inheritance edge, method, and field
    for cls in all_classes.values() {
        let cls_loc = SourceLocation::new(&cls.source_file, cls.source_line, "lua_class")
            .with_owner(&cls.name);
        source_index.register_symbol(&cls.name, cls_loc);
        if let Some(ref sup) = cls.super_class {
            source_index.register_class_inheritance(&cls.name, sup);
        }

        let mut owned_members: Vec<String> = Vec::with_capacity(cls.methods.len() + cls.fields.len());
        for (mname, method) in &cls.methods {
            let mloc = SourceLocation::new(&method.source_file, method.source_line, "lua_method")
                .with_owner(&cls.name);
            let sep = if method.is_colon { ":" } else { "." };
            source_index.register_symbol(format!("{}{}{}", cls.name, sep, mname), mloc.clone());
            source_index.register_member(mname, mloc);
            owned_members.push(mname.clone());
        }

        for (fname, floc) in &cls.field_locations {
            source_index.register_symbol(
                format!("{}.{}", cls.name, fname),
                floc.clone().with_owner(&cls.name),
            );
            owned_members.push(fname.clone());
        }
        for fname in cls.fields.keys() {
            owned_members.push(fname.clone());
        }
        if !owned_members.is_empty() {
            source_index.register_class_members(&cls.name, owned_members);
        }
    }

    // Separate classes that do NOT have explicit `---@class` annotations for `oop_meta.d.lua`,
    // while still emitting cross-file discovered fields for explicit classes as partial extensions
    // only when they don't collide.
    let synthesized_list: Vec<SynthesizedClass> = all_classes
        .values()
        .filter(|c| !explicit_classes.contains(&c.name))
        .cloned()
        .collect();

    let lua_output = render_oop_meta_lua(
        &synthesized_list,
        &detected_factories,
        &factory_ctor_votes,
        config,
    );

    fs::create_dir_all(out_dir)?;
    let out_file: PathBuf = out_dir.join("oop_meta.d.lua");
    let changed = write_if_changed(&out_file, &lua_output)?;

    Ok(OopSynthReport {
        scanned_files: files.len(),
        explicit_annotated_classes: explicit_classes.len(),
        synthesized_classes: synthesized_list,
        detected_factories: detected_factories.into_iter().collect(),
        cross_file_merged_members,
        explicit_class_fields,
        output_file: Some(out_file.to_string_lossy().to_string()),
        changed,
    })
}

fn extract_explicit_doc_class_fields(
    content: &str,
) -> (BTreeMap<String, Vec<String>>, BTreeMap<String, Vec<String>>) {
    let mut fields_out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut supers_out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if !content.contains("---@class") {
        return (fields_out, supers_out);
    }
    let mut current_class: Option<String> = None;
    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if let Some(rest) = trimmed.strip_prefix("---@class ") {
            let trimmed_rest = rest.trim_start();
            let cls = trimmed_rest
                .split(|c: char| c.is_whitespace() || c == ':' || c == '<')
                .next()
                .unwrap_or("")
                .trim();
            if !cls.is_empty() {
                // Extract `---@class Sub : SuperA, SuperB` base class names
                if let Some(colon_idx) = trimmed_rest.find(':') {
                    let after_colon = &trimmed_rest[colon_idx + 1..];
                    // Strip trailing inline description after `@` or `--`
                    let before_comment = after_colon
                        .split('@')
                        .next()
                        .unwrap_or(after_colon)
                        .split("--")
                        .next()
                        .unwrap_or(after_colon);
                    for part in before_comment.split(',') {
                        let sup = part
                            .trim()
                            .split(|c: char| c.is_whitespace() || c == '<')
                            .next()
                            .unwrap_or("")
                            .trim();
                        if !sup.is_empty()
                            && sup != cls
                            && sup.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
                            && !matches!(sup, "table" | "any" | "unknown" | "object")
                        {
                            let list = supers_out.entry(cls.to_string()).or_default();
                            if !list.iter().any(|e| e == sup) {
                                list.push(sup.to_string());
                            }
                        }
                    }
                }
                current_class = Some(cls.to_string());
            } else {
                current_class = None;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("---@field ") {
            if let Some(ref cls) = current_class {
                let mut tokens = rest.split_whitespace();
                let first = tokens.next().unwrap_or("");
                let raw_name = if matches!(first, "public" | "private" | "protected" | "package") {
                    tokens.next().unwrap_or("")
                } else {
                    first
                };
                let fname = raw_name.trim_end_matches('?');
                if !fname.is_empty() {
                    let list = fields_out.entry(cls.clone()).or_default();
                    if !list.iter().any(|existing| existing == fname) {
                        list.push(fname.to_string());
                    }
                }
            }
            continue;
        }
        if !trimmed.starts_with("--") {
            current_class = None;
        }
    }
    (fields_out, supers_out)
}

fn register_module_paths(rel_path: &str, source_index: &mut SourceIndex) {
    let stripped = rel_path
        .strip_suffix(".lua.txt")
        .or_else(|| rel_path.strip_suffix(".lua"))
        .unwrap_or(rel_path);
    let stripped = stripped.strip_suffix("/init").unwrap_or(stripped);
    let dot_full = stripped.replace('/', ".");
    source_index.register_lua_module(&dot_full, rel_path);

    // Also register suffix module names (e.g. `Assets.LuaScripts.game.Player` -> `game.Player`, `Player`)
    let parts: Vec<&str> = dot_full.split('.').collect();
    for start in 1..parts.len() {
        let suffix = parts[start..].join(".");
        source_index.register_lua_module(suffix, rel_path);
    }
}

fn extract_oop_file_facts(
    content: &str,
    source_file: &str,
    config: &OopSynthConfig,
) -> CachedOopFileFacts {
    let tree = LuaParser::parse(content, ParserConfig::default());
    let chunk = tree.get_chunk_node();

    let mut explicit_classes_set = BTreeSet::new();
    let mut explicit_classes = Vec::new();
    let (explicit_class_fields, explicit_class_supers) = extract_explicit_doc_class_fields(content);
    let mut declared_map: BTreeMap<String, SynthesizedClass> = BTreeMap::new();
    let mut detected_factories_set = BTreeSet::new();
    let mut module_to_class: BTreeMap<String, String> = BTreeMap::new();

    for tag_class in chunk.descendants::<LuaDocTagClass>() {
        if let Some(name_token) = tag_class.get_name_token() {
            let name = name_token.get_name_text().to_string();
            if !name.is_empty() && explicit_classes_set.insert(name.clone()) {
                let line = offset_to_line_1based(content, usize::from(tag_class.get_range().start()));
                explicit_classes.push((name, line));
            }
        }
    }

    let mut require_aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut var_to_class: BTreeMap<String, String> = BTreeMap::new();
    let mut table_vars: BTreeMap<String, (bool, usize)> = BTreeMap::new();
    let mut self_index_vars: BTreeSet<String> = BTreeSet::new();
    let mut metatable_supers: BTreeMap<String, String> = BTreeMap::new();

    for local_stat in chunk.descendants::<LuaLocalStat>() {
        let names: Vec<_> = local_stat.get_local_name_list().collect();
        let exprs: Vec<_> = local_stat.get_value_exprs().collect();
        let line = offset_to_line_1based(content, usize::from(local_stat.get_range().start()));
        for (name_node, expr) in names.into_iter().zip(exprs.into_iter()) {
            let Some(var_name) = name_node
                .get_name_token()
                .map(|t| t.get_name_text().to_string())
            else {
                continue;
            };

            if let Some(req_mod) = extract_require_module_short_name(&expr) {
                require_aliases.insert(var_name.clone(), req_mod);
            }

            if matches!(expr, LuaExpr::TableExpr(_)) {
                table_vars.insert(var_name.clone(), (false, line));
            }

            if let LuaExpr::CallExpr(call) = &expr {
                if let Some(mut decl) = match_oop_factory_call(
                    &var_name,
                    false,
                    call,
                    &require_aliases,
                    &var_to_class,
                    config,
                ) {
                    decl.source_line = line;
                    if let Some(f) = &decl.factory_used {
                        detected_factories_set.insert(f.clone());
                    }
                    var_to_class.insert(var_name.clone(), decl.name.clone());
                    register_module_class_mapping(source_file, &decl.name, &mut module_to_class);
                    merge_synthesized_class(&mut declared_map, decl, source_file);
                }
            }
        }
    }

    let mut assign_members: Vec<CachedAssignMember> = Vec::new();
    for assign_stat in chunk.descendants::<LuaAssignStat>() {
        let (vars, exprs) = assign_stat.get_var_and_expr_list();
        let line = offset_to_line_1based(content, usize::from(assign_stat.get_range().start()));
        for (var, expr) in vars.into_iter().zip(exprs.into_iter()) {
            match var {
                LuaVarExpr::NameExpr(name_expr) => {
                    let Some(var_name) = name_expr.get_name_text() else {
                        continue;
                    };
                    if let Some(req_mod) = extract_require_module_short_name(&expr) {
                        require_aliases.insert(var_name.clone(), req_mod);
                    }
                    if matches!(expr, LuaExpr::TableExpr(_)) {
                        table_vars.insert(var_name.clone(), (true, line));
                    }
                    if let LuaExpr::CallExpr(call) = &expr {
                        if let Some(mut decl) = match_oop_factory_call(
                            &var_name,
                            true,
                            call,
                            &require_aliases,
                            &var_to_class,
                            config,
                        ) {
                            decl.source_line = line;
                            if let Some(f) = &decl.factory_used {
                                detected_factories_set.insert(f.clone());
                            }
                            var_to_class.insert(var_name.clone(), decl.name.clone());
                            register_module_class_mapping(source_file, &decl.name, &mut module_to_class);
                            merge_synthesized_class(&mut declared_map, decl, source_file);
                        }
                    }
                }
                LuaVarExpr::IndexExpr(index_expr) => {
                    if let Some(LuaExpr::NameExpr(prefix)) = index_expr.get_prefix_expr()
                        && let Some(owner) = prefix.get_name_text()
                        && let Some(LuaIndexKey::Name(key)) = index_expr.get_index_key()
                    {
                        let field_name = key.get_name_text().to_string();
                        if field_name == "__index"
                            && let LuaExpr::NameExpr(rhs) = &expr
                            && rhs.get_name_text().as_deref() == Some(owner.as_str())
                        {
                            self_index_vars.insert(owner);
                        } else if !field_name.starts_with("__") && owner != "self" {
                            if let LuaExpr::ClosureExpr(closure) = &expr {
                                let params: Vec<String> = closure
                                    .get_params_list()
                                    .map(|pl| {
                                        pl.get_params()
                                            .filter_map(|p| {
                                                p.get_name_token()
                                                    .map(|t| t.get_name_text().to_string())
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let is_colon = params.first().map(String::as_str) == Some("self");
                                assign_members.push(CachedAssignMember {
                                    owner_var: owner,
                                    field_name,
                                    is_closure: true,
                                    is_colon,
                                    params,
                                    inferred_ty: String::new(),
                                    line,
                                });
                            } else {
                                assign_members.push(CachedAssignMember {
                                    owner_var: owner,
                                    field_name,
                                    is_closure: false,
                                    is_colon: false,
                                    params: Vec::new(),
                                    inferred_ty: infer_simple_expr_type(&expr),
                                    line,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    for call in chunk.descendants::<LuaCallExpr>() {
        if let Some((target, super_name)) = match_setmetatable_inherit(&call, &require_aliases) {
            metatable_supers.insert(target, super_name);
        }
    }

    for var_name in &self_index_vars {
        if var_to_class.contains_key(var_name) {
            continue;
        }
        if let Some(&(is_global, line)) = table_vars.get(var_name) {
            let super_class = metatable_supers.get(var_name).cloned();
            let decl = SynthesizedClass {
                name: var_name.clone(),
                super_class,
                factory_used: None,
                ctor_name: Some("new".to_string()),
                fields: BTreeMap::new(),
                field_locations: BTreeMap::new(),
                methods: BTreeMap::new(),
                source_file: source_file.to_string(),
                source_line: line,
                is_global_var: is_global,
                has_explicit_annotation: false,
            };
            var_to_class.insert(var_name.clone(), decl.name.clone());
            register_module_class_mapping(source_file, &decl.name, &mut module_to_class);
            merge_synthesized_class(&mut declared_map, decl, source_file);
        }
    }

    for (var_name, _) in &table_vars {
        if !var_to_class.contains_key(var_name) && explicit_classes_set.contains(var_name) {
            var_to_class.insert(var_name.clone(), var_name.clone());
            register_module_class_mapping(source_file, var_name, &mut module_to_class);
        }
    }

    // Extract all `function Owner:Method(...)` / `function Owner.Method(...)` and their `self.<field> = ...`
    let mut func_defs: Vec<CachedFuncDef> = Vec::new();
    for func_stat in chunk.descendants::<LuaFuncStat>() {
        let Some(LuaVarExpr::IndexExpr(index_expr)) = func_stat.get_func_name() else {
            continue;
        };
        let Some(LuaExpr::NameExpr(prefix)) = index_expr.get_prefix_expr() else {
            continue;
        };
        let Some(owner_var) = prefix.get_name_text() else {
            continue;
        };
        let Some(LuaIndexKey::Name(method_tok)) = index_expr.get_index_key() else {
            continue;
        };
        let method_name = method_tok.get_name_text().to_string();
        let is_colon = index_expr
            .get_index_token()
            .map(|t| t.is_colon())
            .unwrap_or(false);
        let func_line = offset_to_line_1based(content, usize::from(func_stat.get_range().start()));

        let params: Vec<String> = func_stat
            .get_closure()
            .and_then(|c| c.get_params_list())
            .map(|plist| {
                plist
                    .get_params()
                    .filter_map(|p| p.get_name_token().map(|t| t.get_name_text().to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let mut self_fields = Vec::new();
        if let Some(closure) = func_stat.get_closure() {
            for assign in closure.descendants::<LuaAssignStat>() {
                let assign_line =
                    offset_to_line_1based(content, usize::from(assign.get_range().start()));
                let (vars, exprs) = assign.get_var_and_expr_list();
                for (var, expr) in vars.into_iter().zip(exprs.into_iter()) {
                    if let LuaVarExpr::IndexExpr(idx) = var
                        && let Some(LuaExpr::NameExpr(recv)) = idx.get_prefix_expr()
                        && recv.get_name_text().as_deref() == Some("self")
                        && let Some(LuaIndexKey::Name(field_tok)) = idx.get_index_key()
                    {
                        self_fields.push((
                            field_tok.get_name_text().to_string(),
                            infer_simple_expr_type(&expr),
                            assign_line,
                        ));
                    }
                }
            }
        }

        func_defs.push(CachedFuncDef {
            owner_var,
            method_name,
            is_colon,
            params,
            line: func_line,
            self_fields,
        });
    }

    CachedOopFileFacts {
        rel_path: source_file.to_string(),
        explicit_classes,
        explicit_class_supers,
        explicit_class_fields,
        declared_classes: declared_map.into_values().collect(),
        detected_factories: detected_factories_set.into_iter().collect(),
        module_classes: module_to_class.into_iter().collect(),
        require_aliases,
        var_to_class,
        func_defs,
        assign_members,
    }
}

fn apply_oop_file_members_across_files(
    facts: &CachedOopFileFacts,
    known_classes: &BTreeSet<String>,
    module_to_class: &BTreeMap<String, String>,
    config: &OopSynthConfig,
    all_classes: &mut BTreeMap<String, SynthesizedClass>,
    factory_ctor_votes: &mut BTreeMap<String, BTreeMap<String, usize>>,
) -> usize {
    let mut cross_file_count = 0usize;

    let resolve_owner_class = |owner_var: &str| -> Option<String> {
        if let Some(c) = facts.var_to_class.get(owner_var) {
            return Some(c.clone());
        }
        if let Some(req_short) = facts.require_aliases.get(owner_var) {
            if let Some(mapped) = module_to_class.get(req_short) {
                return Some(mapped.clone());
            }
            if known_classes.contains(req_short) {
                return Some(req_short.clone());
            }
        }
        if known_classes.contains(owner_var) {
            return Some(owner_var.to_string());
        }
        None
    };

    for fdef in &facts.func_defs {
        let Some(class_name) = resolve_owner_class(&fdef.owner_var) else {
            continue;
        };
        if let Some(cls) = all_classes.get_mut(&class_name) {
            let is_cross_file = cls.source_file != facts.rel_path;
            if is_cross_file {
                cross_file_count += 1;
            }
            cls.methods
                .entry(fdef.method_name.clone())
                .or_insert_with(|| SynthesizedMethod {
                    name: fdef.method_name.clone(),
                    is_colon: fdef.is_colon,
                    params: fdef.params.clone(),
                    source_file: facts.rel_path.clone(),
                    source_line: fdef.line,
                });

            if config.default_ctor_names.contains(&fdef.method_name) {
                cls.ctor_name = Some(fdef.method_name.clone());
                if let Some(factory) = &cls.factory_used {
                    *factory_ctor_votes
                        .entry(factory.clone())
                        .or_default()
                        .entry(fdef.method_name.clone())
                        .or_insert(0) += 1;
                }
            }

            for (field_name, inferred_ty, assign_line) in &fdef.self_fields {
                let is_new = !cls.fields.contains_key(field_name);
                cls.fields
                    .entry(field_name.clone())
                    .and_modify(|existing| {
                        if existing == "any" && inferred_ty != "any" {
                            *existing = inferred_ty.clone();
                        }
                    })
                    .or_insert_with(|| inferred_ty.clone());
                cls.field_locations
                    .entry(field_name.clone())
                    .or_insert_with(|| {
                        SourceLocation::new(&facts.rel_path, *assign_line, "lua_field")
                    });
                if is_new && is_cross_file {
                    cross_file_count += 1;
                }
            }
        }
    }

    for mem in &facts.assign_members {
        let Some(class_name) = resolve_owner_class(&mem.owner_var) else {
            continue;
        };
        if let Some(cls) = all_classes.get_mut(&class_name) {
            let is_cross_file = cls.source_file != facts.rel_path;
            if mem.is_closure {
                if !cls.methods.contains_key(&mem.field_name) {
                    cls.methods.insert(
                        mem.field_name.clone(),
                        SynthesizedMethod {
                            name: mem.field_name.clone(),
                            is_colon: mem.is_colon,
                            params: mem.params.clone(),
                            source_file: facts.rel_path.clone(),
                            source_line: mem.line,
                        },
                    );
                    if is_cross_file {
                        cross_file_count += 1;
                    }
                }
            } else {
                let is_new = !cls.fields.contains_key(&mem.field_name);
                cls.fields
                    .entry(mem.field_name.clone())
                    .and_modify(|existing| {
                        if existing == "any" && mem.inferred_ty != "any" {
                            *existing = mem.inferred_ty.clone();
                        }
                    })
                    .or_insert_with(|| mem.inferred_ty.clone());
                cls.field_locations
                    .entry(mem.field_name.clone())
                    .or_insert_with(|| {
                        SourceLocation::new(&facts.rel_path, mem.line, "lua_field")
                    });
                if is_new && is_cross_file {
                    cross_file_count += 1;
                }
            }
        }
    }

    cross_file_count
}

fn register_module_class_mapping(
    source_file: &str,
    class_name: &str,
    module_to_class: &mut BTreeMap<String, String>,
) {
    let file_stem = Path::new(source_file)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| {
            s.strip_suffix(".lua.txt")
                .or_else(|| s.strip_suffix(".lua"))
                .unwrap_or(s)
        })
        .unwrap_or("");
    if !file_stem.is_empty() {
        module_to_class
            .entry(file_stem.to_string())
            .or_insert_with(|| class_name.to_string());
    }
    module_to_class
        .entry(class_name.to_string())
        .or_insert_with(|| class_name.to_string());
}

fn match_oop_factory_call(
    lhs_var: &str,
    is_global_var: bool,
    call: &LuaCallExpr,
    require_aliases: &BTreeMap<String, String>,
    var_to_class: &BTreeMap<String, String>,
    config: &OopSynthConfig,
) -> Option<SynthesizedClass> {
    let prefix = call.get_prefix_expr()?;
    match prefix {
        LuaExpr::NameExpr(name_expr) => {
            let fn_name = name_expr.get_name_text()?;
            if !config.factory_names.iter().any(|f| f == &fn_name) {
                return None;
            }
            let args: Vec<LuaExpr> = call
                .get_args_list()
                .map(|l| l.get_args().collect())
                .unwrap_or_default();

            let (class_name, super_arg) = match args.first() {
                Some(first) => {
                    if let Some(str_name) = extract_string_literal(first) {
                        let cleaned = sanitize_class_name(&str_name)
                            .unwrap_or_else(|| lhs_var.to_string());
                        (cleaned, args.get(1))
                    } else {
                        (lhs_var.to_string(), Some(first))
                    }
                }
                None => (lhs_var.to_string(), None),
            };

            let super_class =
                super_arg.and_then(|arg| resolve_super_expr(arg, require_aliases, var_to_class));

            Some(SynthesizedClass {
                name: class_name,
                super_class,
                factory_used: Some(fn_name),
                ctor_name: None,
                fields: BTreeMap::new(),
                field_locations: BTreeMap::new(),
                methods: BTreeMap::new(),
                source_file: String::new(),
                source_line: 1,
                is_global_var,
                has_explicit_annotation: false,
            })
        }
        LuaExpr::IndexExpr(index_expr) => {
            let method_name = match index_expr.get_index_key()? {
                LuaIndexKey::Name(tok) => tok.get_name_text().to_string(),
                _ => return None,
            };
            if method_name != "extend" && method_name != "subclass" {
                return None;
            }
            let super_expr = index_expr.get_prefix_expr()?;
            let super_class = resolve_super_expr(&super_expr, require_aliases, var_to_class);
            let args: Vec<LuaExpr> = call
                .get_args_list()
                .map(|l| l.get_args().collect())
                .unwrap_or_default();
            let class_name = args
                .first()
                .and_then(extract_string_literal)
                .and_then(|s| sanitize_class_name(&s))
                .unwrap_or_else(|| lhs_var.to_string());

            Some(SynthesizedClass {
                name: class_name,
                super_class,
                factory_used: None,
                ctor_name: None,
                fields: BTreeMap::new(),
                field_locations: BTreeMap::new(),
                methods: BTreeMap::new(),
                source_file: String::new(),
                source_line: 1,
                is_global_var,
                has_explicit_annotation: false,
            })
        }
        _ => None,
    }
}

fn match_setmetatable_inherit(
    call: &LuaCallExpr,
    require_aliases: &BTreeMap<String, String>,
) -> Option<(String, String)> {
    let LuaExpr::NameExpr(prefix) = call.get_prefix_expr()? else {
        return None;
    };
    if prefix.get_name_text().as_deref() != Some("setmetatable") {
        return None;
    }
    let args: Vec<LuaExpr> = call.get_args_list()?.get_args().collect();
    if args.len() != 2 {
        return None;
    }
    let LuaExpr::NameExpr(target_expr) = &args[0] else {
        return None;
    };
    let target_name = target_expr.get_name_text()?;

    let super_name = match &args[1] {
        LuaExpr::NameExpr(mt_name) => {
            let raw = mt_name.get_name_text()?;
            if raw == target_name {
                return None;
            }
            require_aliases.get(&raw).cloned().unwrap_or(raw)
        }
        LuaExpr::TableExpr(tbl) => {
            let mut found = None;
            for (field, key) in tbl.get_fields_with_keys() {
                if let LuaIndexKey::Name(k) = key
                    && k.get_name_text() == "__index"
                    && let Some(LuaExpr::NameExpr(val)) = field.get_value_expr()
                    && let Some(raw) = val.get_name_text()
                    && raw != target_name
                {
                    found = Some(require_aliases.get(&raw).cloned().unwrap_or(raw));
                }
            }
            found?
        }
        _ => return None,
    };

    Some((target_name, super_name))
}

fn resolve_super_expr(
    expr: &LuaExpr,
    require_aliases: &BTreeMap<String, String>,
    var_to_class: &BTreeMap<String, String>,
) -> Option<String> {
    match expr {
        LuaExpr::NameExpr(name_expr) => {
            let raw = name_expr.get_name_text()?;
            if let Some(mapped) = var_to_class.get(&raw) {
                return Some(mapped.clone());
            }
            if let Some(mapped) = require_aliases.get(&raw) {
                return Some(mapped.clone());
            }
            sanitize_class_name(&raw)
        }
        LuaExpr::LiteralExpr(_) => {
            extract_string_literal(expr).and_then(|s| sanitize_class_name(&s))
        }
        LuaExpr::CallExpr(_) => extract_require_module_short_name(expr),
        LuaExpr::IndexExpr(idx) => {
            let text = idx.syntax().text().to_string();
            sanitize_class_name(&text)
        }
        _ => None,
    }
}

pub fn extract_require_module_short_name(expr: &LuaExpr) -> Option<String> {
    let LuaExpr::CallExpr(call) = expr else {
        return None;
    };
    let LuaExpr::NameExpr(fn_expr) = call.get_prefix_expr()? else {
        return None;
    };
    let fn_name = fn_expr.get_name_text()?;
    if !matches!(
        fn_name.as_str(),
        "require" | "import" | "include" | "LoadLua" | "require_ex" | "safe_require"
    ) {
        return None;
    }
    let first_arg = call.get_args_list()?.get_args().next()?;
    let mod_path = extract_string_literal(&first_arg)?;
    let short = mod_path
        .rsplit(['.', '/'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    sanitize_class_name(short)
}

pub fn extract_string_literal(expr: &LuaExpr) -> Option<String> {
    let LuaExpr::LiteralExpr(lit) = expr else {
        return None;
    };
    match lit.get_literal()? {
        LuaLiteralToken::String(s) => Some(s.get_value()),
        _ => None,
    }
}

pub fn infer_simple_expr_type(expr: &LuaExpr) -> String {
    match expr {
        LuaExpr::LiteralExpr(lit) => match lit.get_literal() {
            Some(LuaLiteralToken::Number(n)) => {
                if n.is_int() {
                    "integer".to_string()
                } else {
                    "number".to_string()
                }
            }
            Some(LuaLiteralToken::String(_)) => "string".to_string(),
            Some(LuaLiteralToken::Bool(_)) => "boolean".to_string(),
            _ => "any".to_string(),
        },
        LuaExpr::TableExpr(_) => "table".to_string(),
        LuaExpr::ClosureExpr(_) => "function".to_string(),
        LuaExpr::CallExpr(call) => {
            if let Some(prefix) = call.get_prefix_expr() {
                let text = prefix.syntax().text().to_string();
                if text.starts_with("CS.") {
                    return text;
                }
            }
            "any".to_string()
        }
        _ => "any".to_string(),
    }
}

pub fn sanitize_class_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        && trimmed
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn merge_synthesized_class(
    map: &mut BTreeMap<String, SynthesizedClass>,
    mut decl: SynthesizedClass,
    source_file: &str,
) {
    decl.source_file = source_file.to_string();
    map.entry(decl.name.clone())
        .and_modify(|existing| {
            if existing.super_class.is_none() && decl.super_class.is_some() {
                existing.super_class = decl.super_class.clone();
            }
            if existing.ctor_name.is_none() && decl.ctor_name.is_some() {
                existing.ctor_name = decl.ctor_name.clone();
            }
            if existing.factory_used.is_none() && decl.factory_used.is_some() {
                existing.factory_used = decl.factory_used.clone();
            }
            existing.is_global_var = existing.is_global_var || decl.is_global_var;
        })
        .or_insert(decl);
}

fn render_oop_meta_lua(
    classes: &[SynthesizedClass],
    detected_factories: &BTreeSet<String>,
    factory_ctor_votes: &BTreeMap<String, BTreeMap<String, usize>>,
    config: &OopSynthConfig,
) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated by emmy_luals (Cross-File OOP Zero-Annotation Synthesizer).\n");
    out.push_str("-- Do not edit manually; regenerate via Tools -> EmmyLua -> Sync OOP & Unity Metadata.\n\n");

    if !detected_factories.is_empty() {
        out.push_str("---@class Attribute\n");
        out.push_str("---@class constructor: Attribute\n");
        out.push_str("---@overload fun(name: string, root_class?: string, strip_self?: boolean, return_mode?: \"self\"|\"doc\"|\"default\")\n\n");

        for factory in detected_factories {
            let best_ctor = factory_ctor_votes
                .get(factory)
                .and_then(|votes| votes.iter().max_by_key(|(_, c)| *c).map(|(k, _)| k.as_str()))
                .or_else(|| config.default_ctor_names.first().map(|s| s.as_str()))
                .unwrap_or("ctor");

            out.push_str(&format!(
                "---@generic T, S\n\
                 ---@[constructor(\"{ctor}\", nil, true, \"self\")]\n\
                 ---@param name `T`\n\
                 ---@param super? S\n\
                 ---@return T\n\
                 function {factory}(name, super) end\n\n",
                ctor = best_ctor,
                factory = factory
            ));
        }
    }

    for cls in classes {
        let cls_loc = SourceLocation::new(&cls.source_file, cls.source_line, "lua_class");
        out.push_str(&cls_loc.format_marker());
        out.push('\n');
        if let Some(super_cls) = &cls.super_class {
            out.push_str(&format!("---@class {} : {}\n", cls.name, super_cls));
        } else {
            out.push_str(&format!("---@class {}\n", cls.name));
        }
        for (field_name, field_ty) in &cls.fields {
            if let Some(floc) = cls.field_locations.get(field_name) {
                out.push_str(&floc.format_marker());
                out.push('\n');
            }
            out.push_str(&format!("---@field {} {}\n", field_name, field_ty));
        }
        if cls.factory_used.is_some() {
            out.push_str(&format!("---@field new fun(...): {}\n", cls.name));
            out.push_str(&format!("---@overload fun(...): {}\n", cls.name));
        }
        let local_sym = format!("__emmy_oop_{}", cls.name.replace('.', "_"));
        if cls.is_global_var && !cls.name.contains('.') {
            out.push_str(&format!("{} = {{}}\n\n", cls.name));
        } else {
            out.push_str(&format!("local {} = {{}}\n\n", local_sym));
        }
    }

    out
}

pub fn write_if_changed(path: &Path, content: &str) -> Result<bool, std::io::Error> {
    if let Ok(existing) = fs::read_to_string(path)
        && existing == content
    {
        return Ok(false);
    }
    fs::write(path, content)?;
    Ok(true)
}

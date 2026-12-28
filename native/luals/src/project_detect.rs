use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use emmylua_parser::{
    LuaAssignStat, LuaAstNode, LuaCallExpr, LuaExpr, LuaIndexKey, LuaLiteralToken, LuaLocalStat,
    LuaParser, ParserConfig,
};
use serde::{Deserialize, Serialize};
use walkdir::{DirEntry, WalkDir};

pub const DEFAULT_OOP_FACTORIES: &[&str] = &[
    "class",
    "Class",
    "BaseClass",
    "DefineClass",
    "middleclass",
    "CreateClass",
];

pub const KNOWN_REQUIRE_LIKE_CANDIDATES: &[&str] = &[
    "import",
    "include",
    "dofile",
    "loadfile",
    "LoadLua",
    "require_ex",
    "safe_require",
];

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".idea",
    ".vscode",
    ".emmy",
    ".gradle",
    ".agents",
    ".aibridge",
    ".claude",
    ".codex",
    ".local",
    "Library",
    "Temp",
    "Logs",
    "obj",
    "Obj",
    "Builds",
    "Build",
    "Bundles",
    "Bundles_Build",
    "SDKCache",
    "Packages",
    "StreamingAssets",
    "UserSettings",
    "XfogLogs",
    "xcode",
    "worktrees",
    "node_modules",
    "target",
    "build",
    "__pycache__",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuggestedStringRule {
    pub call: String,
    pub target_templates: Vec<String>,
    pub sample_keys: Vec<String>,
    pub hit_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDetectionReport {
    pub workspace_root: String,
    pub is_unity_project: bool,
    pub unity_root: Option<String>,
    pub unity_version: Option<String>,
    pub has_xlua: bool,
    pub xlua_gen_dirs: Vec<String>,
    pub lua_file_count: usize,
    pub lua_txt_file_count: usize,
    pub extensions: Vec<String>,
    pub suggested_lua_version: String,
    pub lua_source_roots: Vec<String>,
    pub require_patterns: Vec<String>,
    pub require_like_functions: Vec<String>,
    #[serde(default = "default_auto_require_function")]
    pub preferred_auto_require_function: String,
    pub detected_oop_factories: Vec<String>,
    #[serde(default)]
    pub suggested_string_rules: Vec<SuggestedStringRule>,
    #[serde(default)]
    pub suggested_event_calls: Vec<String>,
    pub has_emmyrc: bool,
    pub has_luarc: bool,
    #[serde(default)]
    pub has_rules_json: bool,
    pub has_unity_editor_api_stubs: bool,
    pub has_generated_meta: bool,
}

fn default_auto_require_function() -> String {
    "require".to_string()
}

pub fn is_ignored_dir(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    entry
        .file_name()
        .to_str()
        .map(|name| {
            name.starts_with('.')
                || IGNORED_DIRS.contains(&name)
                || is_content_hash_archive_dir(name)
        })
        .unwrap_or(false)
}

/// Detects auto-generated content-hash cache/archive directories such as
/// `board_rules_v2-23d85d9d94bddf4d94f27d0511490596...` so monorepos with
/// dozens of build snapshots do not multiply workspace Lua scan times by 10x.
fn is_content_hash_archive_dir(name: &str) -> bool {
    if let Some((_, suffix)) = name.rsplit_once(['-', '_'])
        && suffix.len() >= 16
        && suffix.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return true;
    }
    false
}

pub fn is_lua_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    (lower.ends_with(".lua") || lower.ends_with(".lua.txt")) && !lower.ends_with(".d.lua")
}

pub fn is_lua_txt_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase().ends_with(".lua.txt"))
        .unwrap_or(false)
}

pub fn collect_workspace_lua_files(workspace_root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in WalkDir::new(workspace_root)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
        .flatten()
    {
        if entry.file_type().is_file() && is_lua_file(entry.path()) {
            files.push(entry.into_path());
        }
    }
    files.sort();
    files
}

/// Walks up from `workspace_root` (up to 4 ancestor directories) to locate an enclosing
/// Unity project root containing both `Assets/` and `ProjectSettings/`.
/// This handles the common workflow where developers open only the Lua subfolder
/// (e.g. `<UnityProject>/Product/Lua` or `<UnityProject>/Assets/LuaScripts`).
pub fn find_enclosing_unity_root(workspace_root: &Path) -> Option<PathBuf> {
    let start = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut cur: Option<&Path> = Some(start.as_path());
    for _ in 0..=4 {
        let dir = cur?;
        if dir.join("Assets").is_dir() && dir.join("ProjectSettings").is_dir() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

/// Computes a portable POSIX path from `base` to `target`, using `../` segments when
/// `target` resides in a parent/sibling Unity directory (e.g. `../../Assets/Scripts/Foo.cs`).
pub fn relative_posix_path(base: &Path, target: &Path) -> String {
    let base_abs = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    let target_abs = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());

    if let Ok(rel) = target_abs.strip_prefix(&base_abs) {
        return rel_to_posix(rel);
    }

    let base_comps: Vec<_> = base_abs.components().collect();
    let target_comps: Vec<_> = target_abs.components().collect();
    let mut common = 0usize;
    while common < base_comps.len()
        && common < target_comps.len()
        && base_comps[common] == target_comps[common]
    {
        common += 1;
    }

    if common == 0 {
        return target_abs.to_string_lossy().replace('\\', "/");
    }

    let mut parts: Vec<String> = Vec::new();
    for _ in common..base_comps.len() {
        parts.push("..".to_string());
    }
    for c in &target_comps[common..] {
        if let Some(s) = c.as_os_str().to_str() {
            parts.push(s.to_string());
        }
    }
    parts.join("/")
}

pub fn detect_project(workspace_root: &Path) -> ProjectDetectionReport {
    let enclosing_unity = find_enclosing_unity_root(workspace_root);
    let is_unity_project = enclosing_unity.is_some();
    let assets_dir = workspace_root.join("Assets");
    let workspace_is_unity_root = assets_dir.is_dir() && workspace_root.join("ProjectSettings").is_dir();

    let project_version_file = enclosing_unity
        .as_ref()
        .map(|u| u.join("ProjectSettings").join("ProjectVersion.txt"));
    let unity_version = project_version_file
        .as_ref()
        .filter(|p| p.is_file())
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|content| {
            content
                .lines()
                .find_map(|line| line.strip_prefix("m_EditorVersion:"))
                .map(|v| v.trim().to_string())
        });
    let unity_root = enclosing_unity
        .as_ref()
        .map(|u| u.to_string_lossy().to_string());

    let mut xlua_gen_dirs = BTreeSet::new();
    let mut has_xlua = enclosing_unity
        .as_ref()
        .map(|u| u.join("Assets").join("XLua").is_dir())
        .unwrap_or(false);
    let mut lua_file_count = 0usize;
    let mut lua_txt_file_count = 0usize;
    let mut root_candidates: BTreeMap<String, usize> = BTreeMap::new();
    let mut detected_oop_factories = BTreeSet::new();
    let mut detected_require_like = BTreeSet::new();
    let mut string_call_stats: BTreeMap<String, (usize, BTreeSet<String>)> = BTreeMap::new();
    let mut uses_cs_namespace = false;
    let mut uses_lua54_syntax = false;

    for entry in WalkDir::new(workspace_root)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
        .flatten()
    {
        let path = entry.path();
        if entry.file_type().is_dir() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if name.eq_ignore_ascii_case("XLua") {
                    has_xlua = true;
                    let gen_dir = path.join("Gen");
                    if gen_dir.is_dir()
                        && let Ok(rel) = gen_dir.strip_prefix(workspace_root)
                    {
                        xlua_gen_dirs.insert(rel_to_posix(rel));
                    }
                }
            }
            continue;
        }

        if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            if name.ends_with("Wrap.cs") {
                has_xlua = true;
                if let Some(parent) = path.parent()
                    && let Ok(rel) = parent.strip_prefix(workspace_root)
                {
                    xlua_gen_dirs.insert(rel_to_posix(rel));
                }
            }
        }

        if !is_lua_file(path) {
            continue;
        }

        if is_lua_txt_file(path) {
            lua_txt_file_count += 1;
        } else {
            lua_file_count += 1;
        }

        if let Ok(rel) = path.strip_prefix(workspace_root) {
            if let Some(candidate) = infer_lua_source_root(rel, workspace_is_unity_root) {
                *root_candidates.entry(candidate).or_insert(0) += 1;
            }
        }

        // Fast AST sample scan (cap at 512 files for instant workspace detection)
        if lua_file_count + lua_txt_file_count <= 512
            && let Ok(content) = fs::read_to_string(path)
        {
            if content.contains("CS.") {
                uses_cs_namespace = true;
            }
            if content.contains("<const>") || content.contains("<close>") {
                uses_lua54_syntax = true;
            }
            scan_file_patterns(
                &content,
                &mut detected_oop_factories,
                &mut detected_require_like,
                &mut string_call_stats,
            );
        }
    }

    if uses_cs_namespace && is_unity_project {
        has_xlua = true;
    }

    let mut extensions = vec![".lua".to_string()];
    if lua_txt_file_count > 0 || workspace_is_unity_root {
        extensions.push(".lua.txt".to_string());
    }

    let mut root_pairs: Vec<(String, usize)> = root_candidates
        .into_iter()
        .filter(|(dir, count)| !dir.is_empty() && *count > 0)
        .collect();
    root_pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    root_pairs.truncate(8);
    let mut lua_source_roots: Vec<String> = root_pairs.into_iter().map(|(dir, _)| dir).collect();
    lua_source_roots.sort();
    if lua_source_roots.is_empty() {
        if workspace_is_unity_root && assets_dir.is_dir() {
            lua_source_roots.push("Assets".to_string());
        } else {
            lua_source_roots.push(".".to_string());
        }
    }

    let mut require_patterns = Vec::new();
    require_patterns.push("?.lua".to_string());
    require_patterns.push("?/init.lua".to_string());
    if lua_txt_file_count > 0 || workspace_is_unity_root {
        require_patterns.push("?.lua.txt".to_string());
        require_patterns.push("?/init.lua.txt".to_string());
    }
    for root in &lua_source_roots {
        if root != "." {
            require_patterns.push(format!("{}/?.lua", root));
            require_patterns.push(format!("{}/?/init.lua", root));
            if lua_txt_file_count > 0 || workspace_is_unity_root {
                require_patterns.push(format!("{}/?.lua.txt", root));
                require_patterns.push(format!("{}/?/init.lua.txt", root));
            }
        }
    }

    let suggested_lua_version = if uses_lua54_syntax || has_xlua {
        "Lua5.4".to_string()
    } else {
        "Lua5.4".to_string()
    };

    let has_emmyrc = workspace_root.join(".emmyrc.json").is_file()
        || workspace_root.join(".emmyrc.lua").is_file();
    let has_luarc = workspace_root.join(".luarc.json").is_file();
    let has_rules_json = workspace_root.join(".emmy").join("rules.json").is_file();
    let has_unity_editor_api_stubs = workspace_root.join(".emmy").join("unity-api").is_dir();
    let has_generated_meta = workspace_root.join(".emmy").join("generated").is_dir();

    let (suggested_string_rules, suggested_event_calls) =
        build_suggested_string_rules(&string_call_stats, &detected_require_like);

    // Choose preferred auto-require function: if a require-like function (e.g. `import`) is
    // heavily used and outnumbers `require`, auto-import completions should insert `import(...)`!
    let require_hits = string_call_stats.get("require").map(|(c, _)| *c).unwrap_or(0);
    let mut preferred_auto_require_function = "require".to_string();
    let mut best_alt_hits = 0usize;
    for func in &detected_require_like {
        if func == "dofile" || func == "loadfile" {
            continue;
        }
        let hits = string_call_stats.get(func).map(|(c, _)| *c).unwrap_or(0);
        if hits >= 5 && hits > require_hits && hits > best_alt_hits {
            best_alt_hits = hits;
            preferred_auto_require_function = func.clone();
        }
    }

    ProjectDetectionReport {
        workspace_root: workspace_root.to_string_lossy().to_string(),
        is_unity_project,
        unity_root,
        unity_version,
        has_xlua,
        xlua_gen_dirs: xlua_gen_dirs.into_iter().collect(),
        lua_file_count,
        lua_txt_file_count,
        extensions,
        suggested_lua_version,
        lua_source_roots,
        require_patterns,
        require_like_functions: detected_require_like.into_iter().collect(),
        preferred_auto_require_function,
        detected_oop_factories: detected_oop_factories.into_iter().collect(),
        suggested_string_rules,
        suggested_event_calls,
        has_emmyrc,
        has_luarc,
        has_rules_json,
        has_unity_editor_api_stubs,
        has_generated_meta,
    }
}

pub fn build_recommended_emmyrc(report: &ProjectDetectionReport) -> serde_json::Value {
    let mut libraries = vec![".emmy/generated".to_string()];
    if report.is_unity_project || report.has_unity_editor_api_stubs {
        libraries.push(".emmy/unity-api".to_string());
    }

    let mut ignore_dir = vec![
        ".git".to_string(),
        ".idea".to_string(),
        ".vscode".to_string(),
        ".agents".to_string(),
        ".aibridge".to_string(),
        ".claude".to_string(),
        ".codex".to_string(),
        "node_modules".to_string(),
    ];
    let workspace_is_unity_root = report.is_unity_project
        && report
            .unity_root
            .as_deref()
            .map(|u| u == report.workspace_root)
            .unwrap_or(true);
    if workspace_is_unity_root {
        ignore_dir.extend([
            "Library".to_string(),
            "Temp".to_string(),
            "Logs".to_string(),
            "Obj".to_string(),
            "Builds".to_string(),
            "Bundles".to_string(),
            "Bundles_Build".to_string(),
            "SDKCache".to_string(),
            "Packages".to_string(),
            "UserSettings".to_string(),
        ]);
    }

    let mut globals = Vec::new();
    if report.has_xlua || report.is_unity_project {
        globals.push("CS".to_string());
        globals.push("typeof".to_string());
        globals.push("xlua".to_string());
    }

    serde_json::json!({
        "$schema": "https://raw.githubusercontent.com/EmmyLuaLs/emmylua-analyzer-rust/refs/heads/main/crates/emmylua_code_analysis/resources/schema.json",
        "runtime": {
            "version": report.suggested_lua_version,
            "extensions": report.extensions,
            "requirePattern": report.require_patterns,
            "requireLikeFunction": report.require_like_functions
        },
        "workspace": {
            "ignoreDir": ignore_dir,
            "library": libraries
        },
        "completion": {
            "enable": true,
            "autoRequire": true,
            "autoRequireFunction": report.preferred_auto_require_function,
            "autoRequireSeparator": "."
        },
        "diagnostics": {
            "enable": true,
            "globals": globals
        },
        "hint": {
            "enable": true,
            "paramHint": true,
            "localHint": true,
            "indexHint": true,
            "overrideHint": true
        }
    })
}

fn infer_lua_source_root(rel_path: &Path, is_unity: bool) -> Option<String> {
    let components: Vec<String> = rel_path
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(str::to_string))
        .collect();
    if components.len() <= 1 {
        return Some(".".to_string());
    }
    let dir_parts = &components[..components.len() - 1];
    for (idx, part) in dir_parts.iter().enumerate() {
        let lower = part.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "lua" | "luascripts" | "lua_scripts" | "luacode" | "scripts" | "src"
        ) {
            // Prefer Assets/LuaScripts or Assets/Scripts/Lua over plain Assets/Scripts when deeper Lua dir exists
            if lower == "scripts" && idx + 1 < dir_parts.len() {
                let next_lower = dir_parts[idx + 1].to_ascii_lowercase();
                if next_lower.contains("lua") {
                    return Some(dir_parts[..=idx + 1].join("/"));
                }
            }
            return Some(dir_parts[..=idx].join("/"));
        }
    }
    if is_unity && dir_parts[0].eq_ignore_ascii_case("Assets") {
        if dir_parts.len() >= 2 {
            return Some(dir_parts[..2].join("/"));
        }
        return Some("Assets".to_string());
    }
    Some(dir_parts[0].clone())
}

fn scan_file_patterns(
    content: &str,
    oop_factories: &mut BTreeSet<String>,
    require_like: &mut BTreeSet<String>,
    string_call_stats: &mut BTreeMap<String, (usize, BTreeSet<String>)>,
) {
    let tree = LuaParser::parse(content, ParserConfig::default());
    let chunk = tree.get_chunk_node();

    for local_stat in chunk.descendants::<LuaLocalStat>() {
        for expr in local_stat.get_value_exprs() {
            if let LuaExpr::CallExpr(call) = expr {
                check_factory_call(&call, oop_factories);
            }
        }
    }
    for assign_stat in chunk.descendants::<LuaAssignStat>() {
        let (_, exprs) = assign_stat.get_var_and_expr_list();
        for expr in exprs {
            if let LuaExpr::CallExpr(call) = expr {
                check_factory_call(&call, oop_factories);
            }
        }
    }
    for call in chunk.descendants::<LuaCallExpr>() {
        check_require_like_call(&call, require_like);
        record_string_literal_call(&call, string_call_stats);
    }
}

fn record_string_literal_call(
    call: &LuaCallExpr,
    stats: &mut BTreeMap<String, (usize, BTreeSet<String>)>,
) {
    let Some(args) = call.get_args_list() else {
        return;
    };
    let Some(LuaExpr::LiteralExpr(lit)) = args.get_args().next() else {
        return;
    };
    let Some(LuaLiteralToken::String(str_tok)) = lit.get_literal() else {
        return;
    };
    let key = str_tok.get_value();
    if key.is_empty() || key.len() > 64 || key.contains(' ') || key.contains('\n') {
        return;
    }

    let Some(call_name) = extract_simple_call_signature(call) else {
        return;
    };
    let entry = stats
        .entry(call_name)
        .or_insert_with(|| (0, BTreeSet::new()));
    entry.0 += 1;
    if entry.1.len() < 8 {
        entry.1.insert(key);
    }
}

fn extract_simple_call_signature(call: &LuaCallExpr) -> Option<String> {
    let prefix = call.get_prefix_expr()?;
    match prefix {
        LuaExpr::NameExpr(n) => {
            let name = n.get_name_text()?;
            if name.is_empty() { None } else { Some(name) }
        }
        LuaExpr::IndexExpr(idx) => {
            let recv = match idx.get_prefix_expr()? {
                LuaExpr::NameExpr(n) => n.get_name_text()?,
                _ => return None,
            };
            let member = match idx.get_index_key()? {
                LuaIndexKey::Name(n) => n.get_name_text().to_string(),
                _ => return None,
            };
            if recv == "self"
                || recv == "string"
                || recv == "table"
                || recv == "math"
                || recv == "os"
                || recv == "io"
                || recv == "debug"
                || recv == "utf8"
                || recv == "coroutine"
                || recv == "CS"
            {
                return None;
            }
            let sep = if idx.syntax().text().to_string().contains(':') {
                ":"
            } else {
                "."
            };
            Some(format!("{}{}{}", recv, sep, member))
        }
        _ => None,
    }
}

fn build_suggested_string_rules(
    stats: &BTreeMap<String, (usize, BTreeSet<String>)>,
    require_like: &BTreeSet<String>,
) -> (Vec<SuggestedStringRule>, Vec<String>) {
    let mut rules: Vec<SuggestedStringRule> = Vec::new();
    let mut events: Vec<(usize, String)> = Vec::new();

    for (call, (count, keys)) in stats {
        if *count < 2 || keys.is_empty() {
            continue;
        }
        let short = call.rsplit(['.', ':']).next().unwrap_or(call);
        if short == "require"
            || require_like.contains(short)
            || DEFAULT_OOP_FACTORIES.contains(&short)
            || matches!(
                short,
                "print"
                    | "error"
                    | "assert"
                    | "warn"
                    | "pcall"
                    | "xpcall"
                    | "type"
                    | "tostring"
                    | "tonumber"
                    | "format"
                    | "Log"
                    | "LogError"
                    | "LogWarning"
                    | "LogInfo"
                    | "LogDebug"
                    | "localize"
                    | "Localize"
                    | "L"
                    | "T"
            )
        {
            continue;
        }

        let lower_call = call.to_ascii_lowercase();
        let lower_short = short.to_ascii_lowercase();

        let is_event_call = lower_call.contains("event")
            || lower_short.contains("emit")
            || lower_short.contains("dispatch")
            || lower_short.contains("fire")
            || lower_short.contains("subscribe")
            || lower_short.contains("unsubscribe")
            || lower_short.contains("notify")
            || lower_short.contains("broadcast");

        if is_event_call {
            events.push((*count, call.clone()));
            continue;
        }

        // Only suggest object/class lookup rules when keys look like PascalCase/class identifiers
        // (skip URL/route paths like "game/op", colon keys like "ack:1", or ALL_CAPS config keys).
        let class_like_keys = keys
            .iter()
            .filter(|k| {
                let first = k.chars().next().unwrap_or(' ');
                let has_lower = k.chars().any(|c| c.is_ascii_lowercase());
                first.is_ascii_uppercase()
                    && has_lower
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
            .count();
        if class_like_keys == 0 {
            continue;
        }

        let is_ui_call = lower_call.contains("ui")
            || lower_call.contains("window")
            || lower_call.contains("dialog")
            || lower_call.contains("panel")
            || lower_call.contains("popup")
            || lower_call.contains("view")
            || lower_short.starts_with("open")
            || lower_short.starts_with("show");
        let is_mgr_call = lower_call.contains("mgr")
            || lower_call.contains("manager")
            || lower_call.contains("service")
            || lower_call.contains("system")
            || lower_call.contains("ctrl")
            || lower_call.contains("controller")
            || lower_call.contains("model")
            || (lower_short.starts_with("get")
                && !lower_call.contains("cookie")
                && !lower_call.contains("playerpref")
                && !lower_call.contains("storage"));

        if !is_ui_call && !is_mgr_call {
            continue;
        }

        let target_templates = if is_ui_call {
            vec![
                "{Key}".to_string(),
                "UI{Key}".to_string(),
                "{Key}Dialog".to_string(),
                "{Key}Panel".to_string(),
                "{Key}View".to_string(),
                "{Key}Window".to_string(),
            ]
        } else if lower_call.contains("ctrl") || lower_call.contains("controller") {
            vec![
                "{Key}Controller".to_string(),
                "{Key}Ctrl".to_string(),
                "{Key}".to_string(),
            ]
        } else if lower_call.contains("service") {
            vec!["{Key}Service".to_string(), "{Key}".to_string()]
        } else if lower_call.contains("model") {
            vec!["{Key}Model".to_string(), "{Key}".to_string()]
        } else {
            vec![
                "{Key}Manager".to_string(),
                "{Key}Mgr".to_string(),
                "{Key}Module".to_string(),
                "{Key}".to_string(),
            ]
        };

        rules.push(SuggestedStringRule {
            call: call.clone(),
            target_templates,
            sample_keys: keys.iter().take(5).cloned().collect(),
            hit_count: *count,
        });
    }

    rules.sort_by(|a, b| b.hit_count.cmp(&a.hit_count).then_with(|| a.call.cmp(&b.call)));
    rules.truncate(12);

    events.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let suggested_events: Vec<String> = events.into_iter().take(10).map(|(_, c)| c).collect();

    (rules, suggested_events)
}

fn check_factory_call(call: &LuaCallExpr, out: &mut BTreeSet<String>) {
    let Some(prefix) = call.get_prefix_expr() else {
        return;
    };
    if let LuaExpr::NameExpr(name_expr) = prefix
        && let Some(name) = name_expr.get_name_text()
        && DEFAULT_OOP_FACTORIES.contains(&name.as_str())
    {
        out.insert(name);
    }
}

fn check_require_like_call(call: &LuaCallExpr, out: &mut BTreeSet<String>) {
    let Some(prefix) = call.get_prefix_expr() else {
        return;
    };
    let LuaExpr::NameExpr(name_expr) = prefix else {
        return;
    };
    let Some(name) = name_expr.get_name_text() else {
        return;
    };
    if !KNOWN_REQUIRE_LIKE_CANDIDATES.contains(&name.as_str()) {
        return;
    }
    let Some(args) = call.get_args_list() else {
        return;
    };
    if let Some(LuaExpr::LiteralExpr(lit)) = args.get_args().next()
        && matches!(lit.get_literal(), Some(LuaLiteralToken::String(_)))
    {
        out.insert(name);
    }
}

pub fn rel_to_posix(path: &Path) -> String {
    path.components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

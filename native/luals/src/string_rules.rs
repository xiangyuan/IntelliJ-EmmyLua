use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use emmylua_parser::{LuaAstNode, LuaCallExpr, LuaExpr, LuaIndexKey, LuaParser, ParserConfig};
use serde::{Deserialize, Serialize};

use crate::oop_synth::{SynthesizedClass, extract_string_literal, write_if_changed};
use crate::project_detect::collect_workspace_lua_files;
use crate::source_index::{SourceIndex, SourceLocation};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StringKeyRule {
    /// Function or method name, e.g. `GetMgr`, `Mgr.Get`, `UIMgr:Open`, `Service.Get`
    pub call: String,
    /// Candidate return type templates where `{Key}` is replaced by the string literal argument.
    /// Example: `["{Key}Manager", "{Key}Mgr", "{Key}"]`
    pub target_templates: Vec<String>,
    /// 0-based index of the string key argument (default 0)
    #[serde(default)]
    pub arg_index: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventCollectorRule {
    /// Call patterns whose string arg represents an event name, e.g. `Event.Emit`, `EventMgr:Dispatch`
    pub calls: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRulesConfig {
    #[serde(default = "default_string_key_rules")]
    pub string_key_rules: Vec<StringKeyRule>,
    #[serde(default = "default_event_rules")]
    pub event_rules: EventCollectorRule,
    #[serde(default)]
    pub config_dirs: Vec<String>,
    #[serde(default)]
    pub proto_dirs: Vec<String>,
}

impl Default for WorkspaceRulesConfig {
    fn default() -> Self {
        Self {
            string_key_rules: default_string_key_rules(),
            event_rules: default_event_rules(),
            config_dirs: Vec::new(),
            proto_dirs: Vec::new(),
        }
    }
}

fn default_string_key_rules() -> Vec<StringKeyRule> {
    vec![
        StringKeyRule {
            call: "GetMgr".to_string(),
            target_templates: vec![
                "{Key}Manager".to_string(),
                "{Key}Mgr".to_string(),
                "{Key}".to_string(),
            ],
            arg_index: 0,
        },
        StringKeyRule {
            call: "GetManager".to_string(),
            target_templates: vec![
                "{Key}Manager".to_string(),
                "{Key}Mgr".to_string(),
                "{Key}".to_string(),
            ],
            arg_index: 0,
        },
        StringKeyRule {
            call: "Mgr.Get".to_string(),
            target_templates: vec![
                "{Key}Manager".to_string(),
                "{Key}Mgr".to_string(),
                "{Key}".to_string(),
            ],
            arg_index: 0,
        },
        StringKeyRule {
            call: "ModuleMgr.Get".to_string(),
            target_templates: vec![
                "{Key}Module".to_string(),
                "{Key}Manager".to_string(),
                "{Key}".to_string(),
            ],
            arg_index: 0,
        },
        StringKeyRule {
            call: "UIMgr:Open".to_string(),
            target_templates: vec![
                "{Key}".to_string(),
                "UI{Key}".to_string(),
                "{Key}Panel".to_string(),
                "{Key}View".to_string(),
            ],
            arg_index: 0,
        },
        StringKeyRule {
            call: "UIMgr:Get".to_string(),
            target_templates: vec![
                "{Key}".to_string(),
                "UI{Key}".to_string(),
                "{Key}Panel".to_string(),
                "{Key}View".to_string(),
            ],
            arg_index: 0,
        },
        StringKeyRule {
            call: "UIManager:Open".to_string(),
            target_templates: vec![
                "{Key}".to_string(),
                "UI{Key}".to_string(),
                "{Key}Panel".to_string(),
            ],
            arg_index: 0,
        },
        StringKeyRule {
            call: "UIManager:Get".to_string(),
            target_templates: vec![
                "{Key}".to_string(),
                "UI{Key}".to_string(),
                "{Key}Panel".to_string(),
            ],
            arg_index: 0,
        },
    ]
}

fn default_event_rules() -> EventCollectorRule {
    EventCollectorRule {
        calls: vec![
            "Event.Emit".to_string(),
            "Event.On".to_string(),
            "EventSystem.Emit".to_string(),
            "EventSystem.On".to_string(),
            "EventMgr:Emit".to_string(),
            "EventMgr:On".to_string(),
            "EventMgr:Dispatch".to_string(),
        ],
    }
}

pub fn load_workspace_rules(workspace_root: &Path) -> WorkspaceRulesConfig {
    let rules_path = workspace_root.join(".emmy").join("rules.json");
    if let Ok(content) = fs::read_to_string(&rules_path)
        && let Ok(parsed) = serde_json::from_str::<WorkspaceRulesConfig>(&content)
    {
        return parsed;
    }
    WorkspaceRulesConfig::default()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StringRulesReport {
    pub matched_rules: usize,
    pub generated_overloads: usize,
    pub collected_events: usize,
    pub output_file: Option<String>,
    pub changed: bool,
}

/// Scans workspace Lua files and known classes to generate literal-key overloaded signatures
/// for configured string-key factory/locator rules (e.g. `GetMgr("Bag") -> BagManager`),
/// plus event-name string literal unions, and registers `Call:Key` jump targets in `SourceIndex`.
pub fn synthesize_string_rules(
    workspace_root: &Path,
    out_dir: &Path,
    rules_cfg: &WorkspaceRulesConfig,
    known_classes: &[SynthesizedClass],
    source_index: &mut SourceIndex,
) -> Result<StringRulesReport, std::io::Error> {
    let class_map: BTreeMap<String, &SynthesizedClass> = known_classes
        .iter()
        .map(|c| (c.name.clone(), c))
        .collect();

    // Fast substring pre-filter: only parse Lua files that actually mention one of the
    // configured rule/event call stems (skips ~95%+ of files in large workspaces!).
    let mut fast_needles: BTreeSet<String> = BTreeSet::new();
    for rule in &rules_cfg.string_key_rules {
        let stem = rule.call.rsplit(['.', ':']).next().unwrap_or(&rule.call);
        if !stem.is_empty() {
            fast_needles.insert(stem.to_string());
        }
    }
    for ev in &rules_cfg.event_rules.calls {
        let stem = ev.rsplit(['.', ':']).next().unwrap_or(ev);
        if !stem.is_empty() {
            fast_needles.insert(stem.to_string());
        }
    }

    // Collect string keys actually used at call sites AND match against known classes
    let lua_files = collect_workspace_lua_files(workspace_root);
    let mut observed_calls: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut collected_events: BTreeSet<String> = BTreeSet::new();

    if !fast_needles.is_empty() {
        for path in &lua_files {
            let Ok(content) = fs::read_to_string(path) else {
                continue;
            };
            if !fast_needles.iter().any(|n| content.contains(n.as_str())) {
                continue;
            }
            let tree = LuaParser::parse(&content, ParserConfig::default());
            for call in tree.get_chunk_node().descendants::<LuaCallExpr>() {
                let Some(call_key) = extract_call_key(&call) else {
                    continue;
                };
                let args: Vec<LuaExpr> = call
                    .get_args_list()
                    .map(|l| l.get_args().collect())
                    .unwrap_or_default();

                for rule in &rules_cfg.string_key_rules {
                    if rule.call == call_key
                        && let Some(arg) = args.get(rule.arg_index)
                        && let Some(lit) = extract_string_literal(arg)
                    {
                        observed_calls
                            .entry(rule.call.clone())
                            .or_default()
                            .insert(lit);
                    }
                }

                if rules_cfg.event_rules.calls.iter().any(|c| c == &call_key)
                    && let Some(first) = args.first()
                    && let Some(ev) = extract_string_literal(first)
                    && !ev.is_empty()
                {
                    collected_events.insert(ev);
                }
            }
        }
    }

    // For each rule, build `(key -> target_class)` mapping from BOTH observed calls AND
    // reverse-matching known workspace classes (so typing `GetMgr("` autocompletes ALL managers!).
    let mut resolved_overloads: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut matched_rules = 0usize;
    let mut total_overloads = 0usize;

    for rule in &rules_cfg.string_key_rules {
        let mut pairs: BTreeMap<String, String> = BTreeMap::new();

        // 1. Reverse-match every known class against rule templates (e.g. `BagManager` -> key `"Bag"`)
        for cls_name in class_map.keys() {
            for tpl in &rule.target_templates {
                if let Some(key) = reverse_match_template(tpl, cls_name)
                    && !key.is_empty()
                {
                    // Avoid matching trivial `{Key}` template unless this rule is actually used in workspace
                    if tpl == "{Key}" && !observed_calls.contains_key(&rule.call) {
                        continue;
                    }
                    pairs.entry(key).or_insert_with(|| cls_name.clone());
                }
            }
        }

        // 2. Forward-match explicitly observed string keys at call sites
        if let Some(keys) = observed_calls.get(&rule.call) {
            for key in keys {
                if pairs.contains_key(key) {
                    continue;
                }
                for tpl in &rule.target_templates {
                    let candidate = tpl.replace("{Key}", key);
                    if class_map.contains_key(&candidate) {
                        pairs.insert(key.clone(), candidate);
                        break;
                    }
                }
            }
        }

        // Only emit declarations for rules that actually matched at least one class in this project
        if !pairs.is_empty() && (observed_calls.contains_key(&rule.call) || pairs.len() > 0) {
            // Require at least one observed call OR specific suffix template match so we don't pollute globals
            let has_suffix_match = rule.target_templates.iter().any(|t| t != "{Key}");
            if observed_calls.contains_key(&rule.call) || has_suffix_match {
                for (key, target_cls) in &pairs {
                    if let Some(cls) = class_map.get(target_cls) {
                        let short_fn = rule.call.rsplit(['.', ':']).next().unwrap_or(&rule.call);
                        let loc =
                            SourceLocation::new(&cls.source_file, cls.source_line, "lua_class");
                        source_index.register_string_target(format!("{}:{}", rule.call, key), loc.clone());
                        source_index.register_string_target(format!("{}:{}", short_fn, key), loc);
                    }
                }
                matched_rules += 1;
                total_overloads += pairs.len();
                resolved_overloads.insert(rule.call.clone(), pairs);
            }
        }
    }

    let rendered = render_string_rules_meta(&resolved_overloads, &collected_events, &class_map);
    fs::create_dir_all(out_dir)?;
    let out_file = out_dir.join("string_rules.d.lua");
    let changed = write_if_changed(&out_file, &rendered)?;

    Ok(StringRulesReport {
        matched_rules,
        generated_overloads: total_overloads,
        collected_events: collected_events.len(),
        output_file: Some(out_file.to_string_lossy().to_string()),
        changed,
    })
}

/// Resolves a string-key factory/locator call expression (e.g. `GetMgr("Bag")`) to its
/// matching workspace class name (e.g. `BagManager`) using pure AST + `rules_cfg`.
pub fn resolve_string_rule_return_type(
    call: &LuaCallExpr,
    rules_cfg: &WorkspaceRulesConfig,
    known_classes: &BTreeSet<String>,
) -> Option<String> {
    let call_key = extract_call_key(call)?;
    let args: Vec<LuaExpr> = call
        .get_args_list()
        .map(|l| l.get_args().collect())
        .unwrap_or_default();
    for rule in &rules_cfg.string_key_rules {
        if rule.call == call_key
            && let Some(arg) = args.get(rule.arg_index)
            && let Some(key) = extract_string_literal(arg)
        {
            for tpl in &rule.target_templates {
                let candidate = tpl.replace("{Key}", &key);
                if known_classes.contains(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn extract_call_key(call: &LuaCallExpr) -> Option<String> {
    let prefix = call.get_prefix_expr()?;
    match prefix {
        LuaExpr::NameExpr(name) => name.get_name_text(),
        LuaExpr::IndexExpr(idx) => {
            let recv = match idx.get_prefix_expr()? {
                LuaExpr::NameExpr(n) => n.get_name_text()?,
                _ => return None,
            };
            let member = match idx.get_index_key()? {
                LuaIndexKey::Name(k) => k.get_name_text().to_string(),
                _ => return None,
            };
            let sep = if idx.get_index_token().map(|t| t.is_colon()).unwrap_or(false) {
                ":"
            } else {
                "."
            };
            Some(format!("{}{}{}", recv, sep, member))
        }
        _ => None,
    }
}

fn reverse_match_template(template: &str, class_name: &str) -> Option<String> {
    let (prefix, suffix) = template.split_once("{Key}")?;
    let rest = class_name.strip_prefix(prefix)?;
    let key = rest.strip_suffix(suffix)?;
    if key.is_empty() || key.contains('.') {
        return None;
    }
    Some(key.to_string())
}

fn render_string_rules_meta(
    overloads: &BTreeMap<String, BTreeMap<String, String>>,
    events: &BTreeSet<String>,
    class_map: &BTreeMap<String, &SynthesizedClass>,
) -> String {
    let mut out = String::new();
    out.push_str("---@meta\n");
    out.push_str("-- Auto-generated by emmy_luals (String-Key Framework Rule Synthesizer).\n");
    out.push_str("-- Customize rules in .emmy/rules.json.\n\n");

    if !events.is_empty() {
        let union = events
            .iter()
            .map(|e| format!("\"{}\"", e.replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(" | ");
        out.push_str(&format!("---@alias EmmyEventName {}\n\n", union));
    }

    // Track emitted receiver tables for dotted/colon locators (`Mgr.Get`, `UIMgr:Open`)
    let mut emitted_tables = BTreeSet::new();

    for (call_spec, pairs) in overloads {
        if let Some((recv, member)) = call_spec.split_once(':') {
            if emitted_tables.insert(recv.to_string()) {
                out.push_str(&format!("---@class {}\n{} = {{}}\n", recv, recv));
            }
            for (key, target_cls) in pairs {
                if let Some(cls) = class_map.get(target_cls) {
                    out.push_str(
                        &SourceLocation::new(&cls.source_file, cls.source_line, "lua_class")
                            .format_marker(),
                    );
                    out.push('\n');
                }
                out.push_str(&format!(
                    "---@overload fun(self: {}, key: \"{}\"): {}\n",
                    recv, key, target_cls
                ));
            }
            out.push_str(&format!("function {}:{} (key) end\n\n", recv, member));
        } else if let Some((recv, member)) = call_spec.split_once('.') {
            if emitted_tables.insert(recv.to_string()) {
                out.push_str(&format!("---@class {}\n{} = {{}}\n", recv, recv));
            }
            for (key, target_cls) in pairs {
                if let Some(cls) = class_map.get(target_cls) {
                    out.push_str(
                        &SourceLocation::new(&cls.source_file, cls.source_line, "lua_class")
                            .format_marker(),
                    );
                    out.push('\n');
                }
                out.push_str(&format!(
                    "---@overload fun(key: \"{}\"): {}\n",
                    key, target_cls
                ));
            }
            out.push_str(&format!("function {}.{} (key) end\n\n", recv, member));
        } else {
            for (key, target_cls) in pairs {
                if let Some(cls) = class_map.get(target_cls) {
                    out.push_str(
                        &SourceLocation::new(&cls.source_file, cls.source_line, "lua_class")
                            .format_marker(),
                    );
                    out.push('\n');
                }
                out.push_str(&format!(
                    "---@overload fun(key: \"{}\"): {}\n",
                    key, target_cls
                ));
            }
            out.push_str(&format!("function {} (key) end\n\n", call_spec));
        }
    }

    out
}

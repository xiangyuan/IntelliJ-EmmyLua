use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::oop_synth::write_if_changed;

/// Prefix embedded in generated `.d.lua` files so IntelliJ can transparently redirect
/// Go-To-Definition from synthesized stubs directly into real `.cs`, `.lua`, `.proto`,
/// `.prefab`, or config files at the exact line number.
pub const EMMY_SOURCE_TAG: &str = "-- @emmy-source: ";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourceLocation {
    /// Workspace-relative POSIX path (e.g. `Assets/Scripts/CombatUtil.cs`)
    pub file: String,
    /// 1-based line number
    pub line: usize,
    /// Symbol category: `cs_class`, `cs_method`, `cs_field`, `lua_class`, `lua_method`,
    /// `lua_field`, `proto_message`, `proto_enum`, `config_table`, `prefab_node`
    pub kind: String,
    /// Optional owning class/type name (e.g. `Player` or `CS.MyGame.CombatUtil`) used to
    /// rank fallback cross-file Go-To-Definition candidates by duck-type member overlap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

impl SourceLocation {
    pub fn new(file: impl Into<String>, line: usize, kind: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            line: line.max(1),
            kind: kind.into(),
            owner: None,
        }
    }

    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        let own = owner.into();
        if !own.is_empty() {
            self.owner = Some(own);
        }
        self
    }

    pub fn format_marker(&self) -> String {
        format!("{}{}:{}", EMMY_SOURCE_TAG, self.file, self.line)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrefabOutletPreview {
    pub name: String,
    pub component_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrefabClassLink {
    pub file: String,
    pub line: usize,
    pub prefab_name: String,
    pub outlet_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_type: Option<String>,
    #[serde(default)]
    pub sample_outlets: Vec<String>,
    #[serde(default)]
    pub outlets: Vec<PrefabOutletPreview>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CsCallbackSite {
    pub file: String,
    pub line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cs_class: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub snippet: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceIndex {
    /// Fully qualified symbol key -> source location
    /// Examples:
    ///   `CS.MyGame.CombatUtil`
    ///   `CS.MyGame.CombatUtil.CalcDamage`
    ///   `CS.MyGame.CombatUtil:GetTagName`
    ///   `Dog`, `Dog:getHp`, `Dog.hp`
    ///   `game.LoginReq`
    pub symbols: BTreeMap<String, SourceLocation>,

    /// String-rule / lookup key -> source location
    /// Examples:
    ///   `GetMgr:Bag` -> `src/BagManager.lua:1`
    ///   `UI:Root/Btn_Start` -> `Assets/UI/MainPanel.prefab:42`
    pub string_targets: BTreeMap<String, SourceLocation>,

    /// Lua module name (`game.Animal` or `Animal`) -> workspace-relative file path
    pub lua_modules: BTreeMap<String, String>,

    /// Short member/method name -> candidate locations (for fallback cross-file jump)
    pub member_index: BTreeMap<String, Vec<SourceLocation>>,

    /// Owning class/type name -> known field & method names (for duck-type fallback ranking)
    #[serde(default)]
    pub class_members: BTreeMap<String, Vec<String>>,

    /// Lua UI class name -> bound Unity Prefab(s) & LuaOutlet summaries (for editor gutter icons)
    #[serde(default)]
    pub class_prefabs: BTreeMap<String, Vec<PrefabClassLink>>,

    /// Lua class name -> direct base class name(s) (both `Class("Sub", Base)` and `---@class Sub : Base`)
    #[serde(default)]
    pub class_supers: BTreeMap<String, Vec<String>>,

    /// Lua base class name -> direct subclass name(s) (for subclass & method override gutter icons)
    #[serde(default)]
    pub class_subclasses: BTreeMap<String, Vec<String>>,

    /// Lua callback method name (e.g. `OnInitialize`, `OnShow`, `OnFinalize`, `RunEverySecond`)
    /// -> C# call sites invoking it via xLua `Get<LuaFunction>(...)` / `GetLuaFunction(...)`
    #[serde(default)]
    pub cs_lua_callbacks: BTreeMap<String, Vec<CsCallbackSite>>,
}

impl SourceIndex {
    pub fn register_symbol(&mut self, key: impl Into<String>, loc: SourceLocation) {
        self.symbols.entry(key.into()).or_insert(loc);
    }

    pub fn register_symbol_overwrite(&mut self, key: impl Into<String>, loc: SourceLocation) {
        self.symbols.insert(key.into(), loc);
    }

    pub fn register_member(&mut self, short_name: impl Into<String>, loc: SourceLocation) {
        let entry = self.member_index.entry(short_name.into()).or_default();
        if !entry.contains(&loc) && entry.len() < 24 {
            entry.push(loc);
        }
    }

    pub fn register_class_members<I, S>(&mut self, class_name: impl Into<String>, members: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let key = class_name.into();
        if key.is_empty() {
            return;
        }
        let entry = self.class_members.entry(key).or_default();
        for m in members {
            let ms = m.into();
            if !ms.is_empty() && !entry.contains(&ms) {
                entry.push(ms);
            }
        }
        entry.sort();
    }

    pub fn register_string_target(&mut self, key: impl Into<String>, loc: SourceLocation) {
        self.string_targets.entry(key.into()).or_insert(loc);
    }

    pub fn register_lua_module(&mut self, module_name: impl Into<String>, rel_path: impl Into<String>) {
        self.lua_modules
            .entry(module_name.into())
            .or_insert_with(|| rel_path.into());
    }

    pub fn register_class_prefab(&mut self, class_name: impl Into<String>, link: PrefabClassLink) {
        let entry = self.class_prefabs.entry(class_name.into()).or_default();
        if let Some(existing) = entry.iter_mut().find(|e| e.file == link.file) {
            if link.outlet_count >= existing.outlet_count {
                *existing = link;
            }
        } else if entry.len() < 12 {
            entry.push(link);
        }
    }

    pub fn register_class_inheritance(
        &mut self,
        sub_class: impl Into<String>,
        super_class: impl Into<String>,
    ) {
        let sub = sub_class.into();
        let sup = super_class.into();
        if sub.is_empty() || sup.is_empty() || sub == sup {
            return;
        }
        let supers = self.class_supers.entry(sub.clone()).or_default();
        if !supers.contains(&sup) {
            supers.push(sup.clone());
        }
        let subs = self.class_subclasses.entry(sup).or_default();
        if !subs.contains(&sub) {
            subs.push(sub);
            subs.sort();
        }
    }

    pub fn register_cs_callback(&mut self, method_name: impl Into<String>, site: CsCallbackSite) {
        let name = method_name.into();
        if name.is_empty() {
            return;
        }
        let entry = self.cs_lua_callbacks.entry(name).or_default();
        if !entry.iter().any(|e| e.file == site.file && e.line == site.line) && entry.len() < 16 {
            entry.push(site);
        }
    }

    pub fn merge_from(&mut self, other: &SourceIndex) {
        for (k, v) in &other.symbols {
            self.symbols.insert(k.clone(), v.clone());
        }
        for (k, v) in &other.string_targets {
            self.string_targets.entry(k.clone()).or_insert_with(|| v.clone());
        }
        for (k, v) in &other.lua_modules {
            self.lua_modules.entry(k.clone()).or_insert_with(|| v.clone());
        }
        for (k, locs) in &other.member_index {
            for loc in locs {
                self.register_member(k.clone(), loc.clone());
            }
        }
        for (cls, members) in &other.class_members {
            self.register_class_members(cls.clone(), members.iter().cloned());
        }
        for (cls, links) in &other.class_prefabs {
            for link in links {
                self.register_class_prefab(cls.clone(), link.clone());
            }
        }
        for (sub, supers) in &other.class_supers {
            for sup in supers {
                self.register_class_inheritance(sub.clone(), sup.clone());
            }
        }
        for (sup, subs) in &other.class_subclasses {
            for sub in subs {
                self.register_class_inheritance(sub.clone(), sup.clone());
            }
        }
        for (method_name, sites) in &other.cs_lua_callbacks {
            for site in sites {
                self.register_cs_callback(method_name.clone(), site.clone());
            }
        }
    }

    pub fn write_to(&self, out_dir: &Path) -> Result<bool, std::io::Error> {
        fs::create_dir_all(out_dir)?;
        let out_file = out_dir.join("source_index.json");
        let content = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string());
        write_if_changed(&out_file, &content)
    }
}

/// Computes 1-based line number from a byte offset in UTF-8 text.
pub fn offset_to_line_1based(content: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(content.len());
    content[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

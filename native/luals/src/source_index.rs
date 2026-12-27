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
}

impl SourceLocation {
    pub fn new(file: impl Into<String>, line: usize, kind: impl Into<String>) -> Self {
        Self {
            file: file.into(),
            line: line.max(1),
            kind: kind.into(),
        }
    }

    pub fn format_marker(&self) -> String {
        format!("{}{}:{}", EMMY_SOURCE_TAG, self.file, self.line)
    }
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
    ///   `FindUI:Root/Btn_Start` -> `Assets/UI/MainPanel.prefab:42`
    pub string_targets: BTreeMap<String, SourceLocation>,

    /// Lua module name (`game.Animal` or `Animal`) -> workspace-relative file path
    pub lua_modules: BTreeMap<String, String>,

    /// Short member/method name -> candidate locations (for fallback cross-file jump)
    pub member_index: BTreeMap<String, Vec<SourceLocation>>,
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
        if !entry.contains(&loc) && entry.len() < 16 {
            entry.push(loc);
        }
    }

    pub fn register_string_target(&mut self, key: impl Into<String>, loc: SourceLocation) {
        self.string_targets.entry(key.into()).or_insert(loc);
    }

    pub fn register_lua_module(&mut self, module_name: impl Into<String>, rel_path: impl Into<String>) {
        self.lua_modules
            .entry(module_name.into())
            .or_insert_with(|| rel_path.into());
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

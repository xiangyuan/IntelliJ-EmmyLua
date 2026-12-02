//! Breakpoint storage and path matching.
//!
//! The IDE sends absolute paths (`/…/Product/Lua/Game/UI/MainView.lua`), while the project's
//! loader produces chunk names such as `@Game.UI.MainView` (`require`) or `Game.UI.MainView` /
//! `init` (`import` / `CallScript` via `LuaEnv.DoString`). Both sides are normalised into
//! lower-case path segments with the extension removed and module dots turned into slashes; a
//! breakpoint matches when one segment list is a suffix of the other. The longest suffix wins.

use std::collections::HashSet;

use crate::proto::BreakPointMsg;

/// Normalises a path or chunk name into comparable segments.
pub fn normalize(path: &str, exts: &[String]) -> Vec<String> {
    let mut s = path.trim();
    if let Some(rest) = s.strip_prefix('@').or_else(|| s.strip_prefix('=')) {
        s = rest;
    }
    let mut s = s.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    let mut s = s.to_lowercase();

    // longest extension first (".lua.txt" before ".lua")
    let mut sorted: Vec<String> = exts
        .iter()
        .filter(|e| !e.is_empty())
        .map(|e| if e.starts_with('.') { e.to_lowercase() } else { format!(".{}", e.to_lowercase()) })
        .collect();
    if sorted.is_empty() {
        sorted.push(".lua".into());
    }
    sorted.sort_by_key(|e| std::cmp::Reverse(e.len()));
    for ext in &sorted {
        if s.len() > ext.len() && s.ends_with(ext.as_str()) {
            s.truncate(s.len() - ext.len());
            break;
        }
    }

    // `Game.UI.MainView` -> `game/ui/mainview` (only for module-looking names)
    if !s.contains('/') && is_module_like(&s) {
        s = s.replace('.', "/");
    }

    s.split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .map(str::to_owned)
        .collect()
}

fn is_module_like(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 512
        && s.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '-')
}

/// Number of trailing segments shared by `a` and `b` if the shorter one is a full suffix of the
/// longer one; `0` otherwise.
pub fn suffix_score(a: &[String], b: &[String]) -> usize {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0;
    }
    if a[a.len() - n..] == b[b.len() - n..] {
        n
    } else {
        0
    }
}

/// Converts a chunk name into something the IDE's `LuaFileUtil.findFile` resolves when we have no
/// breakpoint-backed absolute path: strips `@`, turns module dots into slashes, keeps case.
pub fn display_path(source: &str, exts: &[String]) -> String {
    let s = source.strip_prefix('@').or_else(|| source.strip_prefix('=')).unwrap_or(source);
    let s = s.replace('\\', "/");
    if s.contains('/') {
        return s;
    }
    let lower = s.to_lowercase();
    let has_ext = exts
        .iter()
        .filter(|e| !e.is_empty())
        .any(|e| lower.ends_with(&e.to_lowercase()))
        || lower.ends_with(".lua");
    if !has_ext && is_module_like(&s) {
        s.replace('.', "/")
    } else {
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitCondition {
    Eq(u64),
    Ge(u64),
    Gt(u64),
    Le(u64),
    Lt(u64),
    Mod(u64),
}

impl HitCondition {
    /// Parses standard debugger hit-count expressions: `5`, `== 5`, `= 5`, `>= 5`, `> 5`,
    /// `<= 5`, `< 5`, `% 5`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        let (op, rest) = if let Some(r) = s.strip_prefix(">=") {
            (">=", r)
        } else if let Some(r) = s.strip_prefix("<=") {
            ("<=", r)
        } else if let Some(r) = s.strip_prefix("==") {
            ("==", r)
        } else if let Some(r) = s.strip_prefix('>') {
            (">", r)
        } else if let Some(r) = s.strip_prefix('<') {
            ("<", r)
        } else if let Some(r) = s.strip_prefix('=') {
            ("==", r)
        } else if let Some(r) = s.strip_prefix('%') {
            ("%", r)
        } else {
            ("==", s)
        };
        let n: u64 = rest
            .trim()
            .parse()
            .map_err(|_| format!("invalid hit condition `{s}` (expected e.g. `5`, `>= 3`, `% 10`)"))?;
        match op {
            "==" => Ok(Self::Eq(n)),
            ">=" => Ok(Self::Ge(n)),
            ">" => Ok(Self::Gt(n)),
            "<=" => Ok(Self::Le(n)),
            "<" => Ok(Self::Lt(n)),
            "%" => {
                if n == 0 {
                    Err("hit condition `% 0` divides by zero".into())
                } else {
                    Ok(Self::Mod(n))
                }
            }
            _ => unreachable!(),
        }
    }

    pub fn matches(self, hits: u64) -> bool {
        match self {
            Self::Eq(n) => hits == n,
            Self::Ge(n) => hits >= n,
            Self::Gt(n) => hits > n,
            Self::Le(n) => hits <= n,
            Self::Lt(n) => hits < n,
            Self::Mod(n) => n > 0 && hits % n == 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Breakpoint {
    pub file: String,
    pub line: i32,
    pub condition: Option<String>,
    pub log_message: Option<String>,
    pub hit_condition_raw: Option<String>,
    pub hit_condition: Option<Result<HitCondition, String>>,
    pub hits: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub segs: Vec<String>,
}

impl Breakpoint {
    /// Increments the hit counter and returns `(should_trigger, optional_parse_error)`.
    pub fn record_hit(&self) -> (bool, Option<&str>) {
        let count = self.hits.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        match &self.hit_condition {
            None => (true, None),
            Some(Ok(hc)) => (hc.matches(count), None),
            Some(Err(e)) => (false, Some(e.as_str())),
        }
    }
}

/// Immutable snapshot shared with the hook; replaced wholesale on every change.
#[derive(Debug, Default, Clone)]
pub struct BreakpointSet {
    pub bps: Vec<Breakpoint>,
    pub lines: HashSet<i32>,
    pub exts: Vec<String>,
}

impl BreakpointSet {
    pub fn with_exts(exts: Vec<String>) -> Self {
        Self { exts, ..Default::default() }
    }

    pub fn is_empty(&self) -> bool {
        self.bps.is_empty()
    }

    fn rebuild_lines(&mut self) {
        self.lines = self.bps.iter().map(|b| b.line).collect();
    }

    pub fn set_exts(&mut self, exts: Vec<String>) {
        self.exts = exts;
        for bp in &mut self.bps {
            bp.segs = normalize(&bp.file, &self.exts);
        }
    }

    /// Adds or replaces (same file + line) breakpoints.
    pub fn add(&mut self, msgs: &[BreakPointMsg]) {
        for m in msgs {
            let hc_raw = m.hitCondition.clone().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
            let prev_hits = self
                .bps
                .iter()
                .find(|b| b.line == m.line && b.file == m.file && b.hit_condition_raw == hc_raw)
                .map(|b| b.hits.clone());
            self.bps.retain(|b| !(b.line == m.line && b.file == m.file));
            let hit_condition = hc_raw.as_deref().map(HitCondition::parse);
            self.bps.push(Breakpoint {
                file: m.file.clone(),
                line: m.line,
                condition: m.condition.clone().filter(|c| !c.trim().is_empty()),
                log_message: m.logMessage.clone().filter(|c| !c.is_empty()),
                hit_condition_raw: hc_raw,
                hit_condition,
                hits: prev_hits.unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0))),
                segs: normalize(&m.file, &self.exts),
            });
        }
        self.rebuild_lines();
    }

    pub fn remove(&mut self, msgs: &[BreakPointMsg]) {
        for m in msgs {
            self.bps.retain(|b| !(b.line == m.line && b.file == m.file));
        }
        self.rebuild_lines();
    }

    pub fn clear(&mut self) {
        self.bps.clear();
        self.lines.clear();
    }

    /// Best breakpoint on `line` for a chunk whose normalised segments are `src`.
    pub fn find(&self, line: i32, src: &[String]) -> Option<&Breakpoint> {
        self.bps
            .iter()
            .filter(|b| b.line == line)
            .map(|b| (suffix_score(&b.segs, src), b))
            .filter(|(score, _)| *score > 0)
            .max_by_key(|(score, _)| *score)
            .map(|(_, b)| b)
    }

    /// Absolute file (as sent by the IDE) that best matches `src`, any line.
    pub fn resolve_file(&self, src: &[String]) -> Option<&str> {
        self.bps
            .iter()
            .map(|b| (suffix_score(&b.segs, src), b))
            .filter(|(score, _)| *score > 0)
            .max_by_key(|(score, _)| *score)
            .map(|(_, b)| b.file.as_str())
    }

    /// True if any breakpoint matches the file represented by `src`.
    pub fn has_file(&self, src: &[String]) -> bool {
        self.bps.iter().any(|b| suffix_score(&b.segs, src) > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exts() -> Vec<String> {
        vec![".lua".into(), ".lua.txt".into(), "".into()]
    }

    fn segs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn bp_msg(file: &str, line: i32) -> BreakPointMsg {
        BreakPointMsg { file: file.into(), line, condition: None, logMessage: None, hitCondition: None }
    }

    #[test]
    fn normalizes_project_chunk_names() {
        let e = exts();
        assert_eq!(normalize("@Game.UI.MainView", &e), segs(&["game", "ui", "mainview"]));
        assert_eq!(normalize("Game.UI.MainView", &e), segs(&["game", "ui", "mainview"]));
        assert_eq!(normalize("init", &e), segs(&["init"]));
        assert_eq!(normalize("@Game/UI/MainView.lua", &e), segs(&["game", "ui", "mainview"]));
        assert_eq!(normalize("@./Game\\UI\\MainView.lua.txt", &e), segs(&["game", "ui", "mainview"]));
        assert_eq!(
            normalize("/Users/x/Product/Lua/Game/UI/MainView.lua", &e),
            segs(&["users", "x", "product", "lua", "game", "ui", "mainview"])
        );
        // source text (load("...")) must not look like a path
        assert_eq!(normalize("return 1 + 2", &e), segs(&["return 1 + 2"]));
    }

    #[test]
    fn matches_by_longest_suffix() {
        let mut set = BreakpointSet::with_exts(exts());
        set.add(&[
            bp_msg("/p/Lua/Game/UI/MainView.lua", 3),
            bp_msg("/p/Lua/Game/Other/MainView.lua", 3),
        ]);
        let src = normalize("@Game.UI.MainView", &set.exts);
        assert_eq!(set.find(3, &src).unwrap().file, "/p/Lua/Game/UI/MainView.lua");
        assert!(set.find(4, &src).is_none());
        // bare file name is ambiguous: still matches one of them
        assert!(set.find(3, &normalize("MainView", &set.exts)).is_some());
        assert!(set.find(3, &normalize("@Game.UI.Nope", &set.exts)).is_none());
        assert_eq!(set.resolve_file(&src), Some("/p/Lua/Game/UI/MainView.lua"));
    }

    #[test]
    fn add_is_idempotent_and_remove_works() {
        let mut set = BreakpointSet::with_exts(exts());
        let bp = bp_msg("/p/a.lua", 1);
        set.add(&[bp.clone()]);
        set.add(&[bp.clone()]);
        assert_eq!(set.bps.len(), 1);
        set.remove(&[bp]);
        assert!(set.is_empty());
        assert!(set.lines.is_empty());
    }

    #[test]
    fn display_path_for_ide_lookup() {
        let e = exts();
        assert_eq!(display_path("@Game.UI.MainView", &e), "Game/UI/MainView");
        assert_eq!(display_path("Game.UI.MainView", &e), "Game/UI/MainView");
        assert_eq!(display_path("@Game/UI/MainView.lua", &e), "Game/UI/MainView.lua");
        assert_eq!(display_path("init", &e), "init");
        assert_eq!(display_path("main.lua", &e), "main.lua");
    }

    #[test]
    fn hit_condition_parsing_and_matching() {
        assert_eq!(HitCondition::parse("3").unwrap(), HitCondition::Eq(3));
        assert_eq!(HitCondition::parse("== 3").unwrap(), HitCondition::Eq(3));
        assert_eq!(HitCondition::parse(">= 2").unwrap(), HitCondition::Ge(2));
        assert_eq!(HitCondition::parse("> 2").unwrap(), HitCondition::Gt(2));
        assert_eq!(HitCondition::parse("<= 2").unwrap(), HitCondition::Le(2));
        assert_eq!(HitCondition::parse("< 2").unwrap(), HitCondition::Lt(2));
        assert_eq!(HitCondition::parse("% 4").unwrap(), HitCondition::Mod(4));
        assert!(HitCondition::parse("% 0").is_err());
        assert!(HitCondition::parse("abc").is_err());

        assert!(!HitCondition::Eq(3).matches(2));
        assert!(HitCondition::Eq(3).matches(3));
        assert!(!HitCondition::Eq(3).matches(4));
        assert!(HitCondition::Mod(3).matches(3));
        assert!(HitCondition::Mod(3).matches(6));
        assert!(!HitCondition::Mod(3).matches(5));
    }
}

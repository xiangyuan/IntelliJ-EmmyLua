use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::config_scan::ConfigScanReport;
use crate::oop_synth::{CachedOopFileFacts, OopSynthConfig, OopSynthReport};
use crate::prefab_scan::PrefabScanReport;
use crate::project_detect::{ProjectDetectionReport, is_ignored_dir, is_lua_file, rel_to_posix};
use crate::proto_scan::ProtoScanReport;
use crate::runtime_snapshot::RuntimeSnapshotReport;
use crate::source_index::SourceIndex;
use crate::static_infer::{CachedStaticFileFacts, StaticInferReport};
use crate::string_rules::{StringRulesReport, WorkspaceRulesConfig};
use crate::unity_scan::UnityScanReport;

pub const SYNC_CACHE_SCHEMA_VERSION: u32 = 7;
pub const SYNC_CACHE_FILENAME: &str = ".sync_cache_v7.json";
pub const LUA_FILE_CACHE_FILENAME: &str = ".lua_file_cache_v1.json";

/// Separate per-file Lua AST fact cache so warm no-op syncs never even read/deserialize
/// per-file facts, while 1-file Lua edits re-parse ONLY the single edited file!
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LuaPerFileCache {
    pub schema_version: u32,
    pub oop_config_fp: u64,
    pub static_context_fp: u64,
    pub oop_files: BTreeMap<String, (u64, u64, CachedOopFileFacts)>,
    pub static_files: BTreeMap<String, (u64, u64, CachedStaticFileFacts)>,
}

impl LuaPerFileCache {
    pub fn load(out_dir: &Path) -> Self {
        let path = out_dir.join(LUA_FILE_CACHE_FILENAME);
        let Some(raw) = fs::read_to_string(path).ok() else {
            return Self {
                schema_version: SYNC_CACHE_SCHEMA_VERSION,
                ..Default::default()
            };
        };
        let Ok(parsed) = serde_json::from_str::<Self>(&raw) else {
            return Self {
                schema_version: SYNC_CACHE_SCHEMA_VERSION,
                ..Default::default()
            };
        };
        if parsed.schema_version != SYNC_CACHE_SCHEMA_VERSION {
            return Self {
                schema_version: SYNC_CACHE_SCHEMA_VERSION,
                ..Default::default()
            };
        }
        parsed
    }

    pub fn save(&self, out_dir: &Path) -> Result<(), std::io::Error> {
        fs::create_dir_all(out_dir)?;
        let path = out_dir.join(LUA_FILE_CACHE_FILENAME);
        let json = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string());
        fs::write(path, json)
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCacheState {
    pub schema_version: u32,
    pub detection_fp: u64,
    pub detection: Option<ProjectDetectionReport>,

    pub lua_fp: u64,
    pub lua_file_stamps: BTreeMap<String, (u64, u64)>,
    pub lua_cs_prefixes: BTreeSet<String>,
    pub oop: Option<OopSynthReport>,
    pub oop_index: SourceIndex,
    pub known_class_names: BTreeSet<String>,

    pub string_rules_fp: u64,
    pub string_rules: Option<StringRulesReport>,
    pub string_rules_index: SourceIndex,

    pub static_infer_fp: u64,
    pub static_infer: Option<StaticInferReport>,

    pub unity_fp: u64,
    pub unity: Option<UnityScanReport>,
    pub unity_index: SourceIndex,

    pub prefabs_fp: u64,
    pub prefabs: Option<PrefabScanReport>,
    pub prefabs_index: SourceIndex,

    pub protos_fp: u64,
    pub protos: Option<ProtoScanReport>,
    pub protos_index: SourceIndex,

    pub configs_fp: u64,
    pub configs: Option<ConfigScanReport>,
    pub configs_index: SourceIndex,

    pub snapshot_fp: u64,
    pub snapshot: Option<RuntimeSnapshotReport>,
    pub snapshot_index: SourceIndex,
}

impl SyncCacheState {
    pub fn load(out_dir: &Path) -> Option<Self> {
        let path = out_dir.join(SYNC_CACHE_FILENAME);
        let raw = fs::read_to_string(path).ok()?;
        let parsed: Self = serde_json::from_str(&raw).ok()?;
        if parsed.schema_version != SYNC_CACHE_SCHEMA_VERSION {
            return None;
        }
        Some(parsed)
    }

    pub fn save(&self, out_dir: &Path) -> Result<(), std::io::Error> {
        fs::create_dir_all(out_dir)?;
        let path = out_dir.join(SYNC_CACHE_FILENAME);
        let json = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string());
        fs::write(path, json)
    }
}

#[derive(Debug, Default)]
pub struct WorkspaceFingerprints {
    pub detection_fp: u64,
    pub lua_fp: u64,
    pub lua_file_stamps: BTreeMap<String, (u64, u64)>,
    pub protos_fp: u64,
    pub configs_fp: u64,
    pub rules_fp: u64,
    pub snapshot_file_fp: u64,
    pub unity_fp: u64,
    pub prefabs_fp: u64,
}

pub struct FnvHasher(u64);

impl FnvHasher {
    pub fn new() -> Self {
        Self(0xcbf29ce484222325)
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    pub fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
        self.write_bytes(&[0xff]);
    }

    pub fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    pub fn finish(&self) -> u64 {
        self.0
    }
}

impl Default for FnvHasher {
    fn default() -> Self {
        Self::new()
    }
}

pub fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    Some((size, mtime_nanos))
}

fn stamp_from_entry(entry: &walkdir::DirEntry) -> (u64, u64) {
    entry
        .metadata()
        .ok()
        .map(|meta| {
            let size = meta.len();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            (size, mtime)
        })
        .unwrap_or((0, 0))
}

pub fn hash_entries(entries: &[(String, u64, u64)], salt: u64) -> u64 {
    let mut h = FnvHasher::new();
    h.write_u64(salt);
    for (rel, size, mtime) in entries {
        h.write_str(rel);
        h.write_u64(*size);
        h.write_u64(*mtime);
    }
    h.finish()
}

pub fn hash_oop_config(cfg: &OopSynthConfig) -> u64 {
    let mut h = FnvHasher::new();
    for f in &cfg.factory_names {
        h.write_str(f);
    }
    h.write_str("::");
    for c in &cfg.default_ctor_names {
        h.write_str(c);
    }
    h.finish()
}

pub fn hash_rules_config(cfg: &WorkspaceRulesConfig) -> u64 {
    let mut h = FnvHasher::new();
    if let Ok(s) = serde_json::to_string(cfg) {
        h.write_str(&s);
    }
    h.finish()
}

pub fn hash_string_set(set: &BTreeSet<String>) -> u64 {
    let mut h = FnvHasher::new();
    for item in set {
        h.write_str(item);
    }
    h.finish()
}

/// Computes metadata-only (`size + mtime_nanos`) fingerprints for every sync subsystem
/// without reading file contents, completing in ~15-35ms even on 1,500+ file workspaces.
pub fn compute_workspace_fingerprints(
    workspace_root: &Path,
    unity_root: Option<&Path>,
    oop_config: &OopSynthConfig,
    rules_cfg: &WorkspaceRulesConfig,
    force_unity: bool,
) -> WorkspaceFingerprints {
    let mut lua_entries: Vec<(String, u64, u64)> = Vec::new();
    let mut lua_stamps: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut proto_entries: Vec<(String, u64, u64)> = Vec::new();
    let mut config_entries: Vec<(String, u64, u64)> = Vec::new();
    let mut detection_paths: Vec<(String, u64, u64)> = Vec::new();

    for entry in WalkDir::new(workspace_root)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let rel = path
            .strip_prefix(workspace_root)
            .map(rel_to_posix)
            .unwrap_or_else(|_| path.to_string_lossy().to_string());
        let (size, mtime) = stamp_from_entry(&entry);

        if is_lua_file(path) {
            lua_entries.push((rel.clone(), size, mtime));
            lua_stamps.insert(rel.clone(), (size, mtime));
            // For detection fingerprint, track file existence/layout (not every edit inside body)
            detection_paths.push((rel.clone(), 0, 0));
            if looks_like_config_path(&rel, &rules_cfg.config_dirs) {
                config_entries.push((rel, size, mtime));
            }
            continue;
        }

        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "proto" | "sproto" => proto_entries.push((rel, size, mtime)),
            "json" | "csv" => {
                if looks_like_config_path(&rel, &rules_cfg.config_dirs) {
                    config_entries.push((rel, size, mtime));
                }
            }
            _ => {}
        }
    }

    lua_entries.sort_by(|a, b| a.0.cmp(&b.0));
    proto_entries.sort_by(|a, b| a.0.cmp(&b.0));
    config_entries.sort_by(|a, b| a.0.cmp(&b.0));
    detection_paths.sort_by(|a, b| a.0.cmp(&b.0));

    // Config & sentinel files affecting detection / rules / snapshot
    for sentinel in [
        workspace_root.join(".emmyrc.json"),
        workspace_root.join(".emmyrc.lua"),
        workspace_root.join(".luarc.json"),
        workspace_root.join(".emmy").join("rules.json"),
    ] {
        let key = sentinel.to_string_lossy().to_string();
        let (sz, mt) = file_stamp(&sentinel).unwrap_or((0, 0));
        detection_paths.push((key, sz, mt));
    }

    let rules_path = workspace_root.join(".emmy").join("rules.json");
    let rules_file_stamp = file_stamp(&rules_path).unwrap_or((0, 0));
    let mut rules_h = FnvHasher::new();
    rules_h.write_u64(hash_rules_config(rules_cfg));
    rules_h.write_u64(rules_file_stamp.0);
    rules_h.write_u64(rules_file_stamp.1);
    let rules_fp = rules_h.finish();

    let snapshot_path = workspace_root.join(".emmy").join("runtime-snapshot.json");
    let snap_stamp = file_stamp(&snapshot_path).unwrap_or((0, 0));
    let mut snap_h = FnvHasher::new();
    snap_h.write_u64(snap_stamp.0);
    snap_h.write_u64(snap_stamp.1);
    let snapshot_file_fp = snap_h.finish();

    // Unity C# + DLL + Prefab fingerprints
    let mut unity_entries: Vec<(String, u64, u64)> = Vec::new();
    let mut prefab_entries: Vec<(String, u64, u64)> = Vec::new();

    if let Some(u_root) = unity_root {
        let u_root_str = u_root.to_string_lossy().to_string();
        let pv = u_root.join("ProjectSettings").join("ProjectVersion.txt");
        let (pv_sz, pv_mt) = file_stamp(&pv).unwrap_or((0, 0));
        detection_paths.push((format!("unity:{}", u_root_str), pv_sz, pv_mt));
        unity_entries.push(("ProjectVersion.txt".to_string(), pv_sz, pv_mt));

        // `.emmy/unity-api` presence affects core Unity fallback emission
        let unity_api_dir = workspace_root.join(".emmy").join("unity-api");
        if unity_api_dir.is_dir()
            && let Ok(rd) = fs::read_dir(&unity_api_dir)
        {
            for e in rd.flatten() {
                let p = e.path();
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    let (sz, mt) = file_stamp(&p).unwrap_or((0, 0));
                    unity_entries.push((format!("unity-api/{}", name), sz, mt));
                }
            }
        }

        // ScriptAssemblies & HybridCLR HotUpdate DLLs
        for dll_dir in [
            u_root.join("Library").join("ScriptAssemblies"),
            u_root.join("HybridCLRData").join("HotUpdateDlls"),
            u_root.join("Assets").join("HotUpdateDlls"),
            u_root.join("Assets").join("HotfixDlls"),
        ] {
            if !dll_dir.is_dir() {
                continue;
            }
            for entry in WalkDir::new(&dll_dir).max_depth(3).into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path();
                if p.extension().and_then(|s| s.to_str()) == Some("dll") {
                    let rel = p
                        .strip_prefix(u_root)
                        .map(rel_to_posix)
                        .unwrap_or_else(|_| p.to_string_lossy().to_string());
                    let (sz, mt) = stamp_from_entry(&entry);
                    unity_entries.push((rel, sz, mt));
                }
            }
        }

        // Single walk over `Assets/` for `.cs`, `.dll`, `.prefab`, `.cs.meta`
        let assets_dir = u_root.join("Assets");
        let scan_root = if assets_dir.is_dir() {
            assets_dir.as_path()
        } else {
            u_root
        };
        for entry in WalkDir::new(scan_root)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || !is_ignored_dir(e))
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let p = entry.path();
            let Some(fname) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if fname.ends_with(".cs") || fname.ends_with(".dll") {
                let rel = p
                    .strip_prefix(u_root)
                    .map(rel_to_posix)
                    .unwrap_or_else(|_| p.to_string_lossy().to_string());
                let (sz, mt) = stamp_from_entry(&entry);
                unity_entries.push((rel, sz, mt));
            } else if fname.ends_with(".prefab")
                || fname.ends_with(".prefab.meta")
                || fname.ends_with(".unity")
                || fname.ends_with(".cs.meta")
            {
                let rel = p
                    .strip_prefix(u_root)
                    .map(rel_to_posix)
                    .unwrap_or_else(|_| p.to_string_lossy().to_string());
                let (sz, mt) = stamp_from_entry(&entry);
                prefab_entries.push((rel, sz, mt));
            }
        }
    }

    unity_entries.sort_by(|a, b| a.0.cmp(&b.0));
    prefab_entries.sort_by(|a, b| a.0.cmp(&b.0));

    let oop_cfg_hash = hash_oop_config(oop_config);
    let mut config_salt = FnvHasher::new();
    for dir in &rules_cfg.config_dirs {
        config_salt.write_str(dir);
    }

    WorkspaceFingerprints {
        detection_fp: hash_entries(&detection_paths, 101),
        lua_fp: hash_entries(&lua_entries, oop_cfg_hash),
        lua_file_stamps: lua_stamps,
        protos_fp: hash_entries(&proto_entries, 202),
        configs_fp: hash_entries(&config_entries, config_salt.finish()),
        rules_fp,
        snapshot_file_fp,
        unity_fp: hash_entries(&unity_entries, if force_unity { 303 } else { 304 }),
        prefabs_fp: hash_entries(&prefab_entries, 404),
    }
}

fn looks_like_config_path(rel_posix: &str, configured_dirs: &[String]) -> bool {
    let lower = rel_posix.to_ascii_lowercase();
    for dir in configured_dirs {
        let norm = dir.trim_matches('/').to_ascii_lowercase();
        if !norm.is_empty()
            && (lower.starts_with(&format!("{}/", norm))
                || lower.contains(&format!("/{}/", norm)))
        {
            return true;
        }
    }
    const HINTS: &[&str] = &[
        "config", "configs", "cfg", "tables", "table", "data", "gamedata", "excel",
    ];
    lower.split('/').any(|seg| HINTS.contains(&seg))
}

/// Checks whether any changed/added Lua files introduce a brand-new `CS.<Ns>` prefix
/// not yet seen by the cached Unity scanner.
pub fn changed_lua_introduces_new_cs_prefix(
    workspace_root: &Path,
    old_stamps: &BTreeMap<String, (u64, u64)>,
    new_stamps: &BTreeMap<String, (u64, u64)>,
    known_prefixes: &BTreeSet<String>,
) -> Option<BTreeSet<String>> {
    let mut discovered = BTreeSet::new();
    let mut any_new = false;
    for (rel, stamp) in new_stamps {
        if old_stamps.get(rel) == Some(stamp) {
            continue;
        }
        let path: PathBuf = workspace_root.join(rel);
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if !content.contains("CS.") {
            continue;
        }
        let bytes = content.as_bytes();
        let mut i = 0usize;
        while let Some(pos) = content[i..].find("CS.") {
            let start = i + pos + 3;
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'.')
            {
                end += 1;
            }
            let chain = content[start..end].trim_end_matches('.');
            if !chain.is_empty() {
                let parts: Vec<&str> = chain.split('.').filter(|s| !s.is_empty()).collect();
                if let Some(first) = parts.first() {
                    if !known_prefixes.contains(*first) {
                        any_new = true;
                    }
                    discovered.insert((*first).to_string());
                }
                if parts.len() >= 2 {
                    let p2 = format!("{}.{}", parts[0], parts[1]);
                    if !known_prefixes.contains(&p2) {
                        any_new = true;
                    }
                    discovered.insert(p2);
                }
            }
            i = end.max(start);
        }
    }
    if any_new { Some(discovered) } else { None }
}

pub fn output_file_exists(output_file: &Option<String>) -> bool {
    match output_file {
        Some(p) => Path::new(p).is_file(),
        None => true,
    }
}

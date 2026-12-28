pub mod config_scan;
pub mod dotnet_meta;
pub mod meta_cache;
pub mod oop_synth;
pub mod prefab_scan;
pub mod project_detect;
pub mod proto_scan;
pub mod runtime_snapshot;
pub mod source_index;
pub mod static_infer;
pub mod string_rules;
pub mod unity_scan;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::config_scan::{ConfigScanReport, scan_config_tables};
use crate::meta_cache::{
    FnvHasher, LuaPerFileCache, SYNC_CACHE_SCHEMA_VERSION, SyncCacheState,
    changed_lua_introduces_new_cs_prefix, compute_workspace_fingerprints, hash_oop_config,
    hash_string_set, output_file_exists,
};
use crate::oop_synth::{OopSynthConfig, OopSynthReport, synthesize_workspace_oop_incremental};
use crate::prefab_scan::{PrefabScanReport, scan_unity_prefabs_with_classes};
use crate::project_detect::{
    ProjectDetectionReport, build_recommended_emmyrc, detect_project, find_enclosing_unity_root,
};
use crate::proto_scan::{ProtoScanReport, scan_protocols};
use crate::runtime_snapshot::{RuntimeSnapshotReport, consume_runtime_snapshot};
use crate::source_index::SourceIndex;
use crate::static_infer::{StaticInferReport, run_static_parameter_inference_incremental};
use crate::string_rules::{StringRulesReport, load_workspace_rules, synthesize_string_rules};
use crate::unity_scan::{
    UnityScanReport, collect_lua_referenced_cs_prefixes, scan_unity_xlua_with_context,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncMetaReport {
    pub detection: ProjectDetectionReport,
    pub oop: OopSynthReport,
    pub static_infer: StaticInferReport,
    pub string_rules: StringRulesReport,
    pub unity: Option<UnityScanReport>,
    pub prefabs: Option<PrefabScanReport>,
    pub protos: ProtoScanReport,
    pub configs: ConfigScanReport,
    pub runtime_snapshot: RuntimeSnapshotReport,
    pub source_index_symbols: usize,
    pub source_index_changed: bool,
    pub emmyrc_written: bool,
    #[serde(default)]
    pub cache_hits: Vec<String>,
    #[serde(default)]
    pub elapsed_ms: u64,
}

pub fn sync_workspace_metadata(
    workspace_root: &Path,
    out_dir: &Path,
    oop_config: &OopSynthConfig,
    force_unity: bool,
    write_emmyrc_if_missing: bool,
) -> Result<SyncMetaReport, std::io::Error> {
    sync_workspace_metadata_with_options(
        workspace_root,
        out_dir,
        oop_config,
        force_unity,
        write_emmyrc_if_missing,
        true,
    )
}

pub fn sync_workspace_metadata_with_options(
    workspace_root: &Path,
    out_dir: &Path,
    oop_config: &OopSynthConfig,
    force_unity: bool,
    write_emmyrc_if_missing: bool,
    use_cache: bool,
) -> Result<SyncMetaReport, std::io::Error> {
    let started = Instant::now();
    let rules_cfg = load_workspace_rules(workspace_root);
    let enclosing_unity = find_enclosing_unity_root(workspace_root);
    let unity_scan_root = enclosing_unity
        .as_deref()
        .or_else(|| if force_unity { Some(workspace_root) } else { None });

    let prev_cache = if use_cache {
        SyncCacheState::load(out_dir)
    } else {
        None
    };

    let fps = compute_workspace_fingerprints(
        workspace_root,
        unity_scan_root,
        oop_config,
        &rules_cfg,
        force_unity,
    );

    let mut next_cache = SyncCacheState {
        schema_version: SYNC_CACHE_SCHEMA_VERSION,
        ..Default::default()
    };
    let mut cache_hits: Vec<String> = Vec::new();
    let mut any_recomputed = false;

    // 0. Project Detection (cached when directory layout & sentinel files are unchanged)
    let detection = if let Some(ref c) = prev_cache
        && c.detection_fp == fps.detection_fp
        && let Some(ref cached_det) = c.detection
    {
        cache_hits.push("detection".to_string());
        cached_det.clone()
    } else {
        any_recomputed = true;
        detect_project(workspace_root)
    };
    next_cache.detection_fp = fps.detection_fp;
    next_cache.detection = Some(detection.clone());

    let mut source_index = SourceIndex::default();

    // Load per-file Lua AST fact cache lazily ONLY when Lua files actually need recomputing
    let oop_needs_recompute = !(prev_cache.as_ref().is_some_and(|c| {
        c.lua_fp == fps.lua_fp
            && c.oop.is_some()
            && output_file_exists(&c.oop.as_ref().unwrap().output_file)
    }));
    let mut sr_h_pre = FnvHasher::new();
    sr_h_pre.write_u64(fps.lua_fp);
    sr_h_pre.write_u64(fps.rules_fp);
    let string_rules_fp_pre = sr_h_pre.finish();
    let static_needs_recompute = !(prev_cache.as_ref().is_some_and(|c| {
        c.static_infer_fp == string_rules_fp_pre
            && c.static_infer.is_some()
            && output_file_exists(&c.static_infer.as_ref().unwrap().output_file)
    }));

    let mut lua_file_cache: Option<LuaPerFileCache> =
        if oop_needs_recompute || static_needs_recompute {
            let mut lfc = if use_cache {
                LuaPerFileCache::load(out_dir)
            } else {
                LuaPerFileCache {
                    schema_version: SYNC_CACHE_SCHEMA_VERSION,
                    ..Default::default()
                }
            };
            let cur_oop_cfg_fp = hash_oop_config(oop_config);
            if lfc.oop_config_fp != cur_oop_cfg_fp {
                lfc.oop_files.clear();
                lfc.oop_config_fp = cur_oop_cfg_fp;
            }
            Some(lfc)
        } else {
            None
        };

    // 1. Cross-file OOP class/field/method synthesis (incremental per-file AST cache!)
    let (oop, oop_index, known_class_names) = if !oop_needs_recompute
        && let Some(ref c) = prev_cache
        && let Some(ref cached_oop) = c.oop
    {
        cache_hits.push("oop".to_string());
        let mut rep = cached_oop.clone();
        rep.changed = false;
        (rep, c.oop_index.clone(), c.known_class_names.clone())
    } else {
        any_recomputed = true;
        let mut sub_index = SourceIndex::default();
        let lfc = lua_file_cache.as_mut().unwrap();
        let rep = synthesize_workspace_oop_incremental(
            workspace_root,
            out_dir,
            oop_config,
            &mut sub_index,
            &fps.lua_file_stamps,
            &mut lfc.oop_files,
        )?;
        let mut classes: BTreeSet<String> = rep
            .synthesized_classes
            .iter()
            .map(|c| c.name.clone())
            .collect();
        for sym in sub_index.symbols.keys() {
            if !sym.contains('.') && !sym.contains(':') {
                classes.insert(sym.clone());
            }
        }
        (rep, sub_index, classes)
    };
    source_index.merge_from(&oop_index);
    next_cache.lua_fp = fps.lua_fp;
    next_cache.lua_file_stamps = fps.lua_file_stamps.clone();
    next_cache.oop = Some(oop.clone());
    next_cache.oop_index = oop_index;
    next_cache.known_class_names = known_class_names.clone();

    // 2. Unity + xLua: run Prefab YAML + LuaOutlet scanner FIRST so all `ComponentType`
    //    references from `LuaOutlet` (`TMPro.TextMeshProUGUI`, `UnityEngine.UI.Slider`,
    //    `CustomText`, etc.) feed directly into `unity_scan`!
    let is_unity_mode = force_unity || detection.is_unity_project || detection.has_xlua;
    let unity_root_path = detection
        .unity_root
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.to_path_buf());

    let mut prefabs_fp_h = FnvHasher::new();
    prefabs_fp_h.write_u64(fps.prefabs_fp);
    for (cls, fset) in &oop.explicit_class_fields {
        prefabs_fp_h.write_str(cls);
        prefabs_fp_h.write_u64(hash_string_set(fset));
    }
    let effective_prefabs_fp = prefabs_fp_h.finish();

    let (prefabs, prefabs_index) = if is_unity_mode {
        if let Some(ref c) = prev_cache
            && c.prefabs_fp == effective_prefabs_fp
            && let Some(ref cached_prefabs) = c.prefabs
            && output_file_exists(&cached_prefabs.output_file)
        {
            cache_hits.push("prefabs".to_string());
            let mut rep = cached_prefabs.clone();
            rep.changed = false;
            (Some(rep), c.prefabs_index.clone())
        } else {
            any_recomputed = true;
            let mut sub_index = SourceIndex::default();
            let rep = scan_unity_prefabs_with_classes(
                workspace_root,
                &unity_root_path,
                out_dir,
                &known_class_names,
                &oop.explicit_class_fields,
                &mut sub_index,
            )?;
            (Some(rep), sub_index)
        }
    } else {
        (None, SourceIndex::default())
    };
    source_index.merge_from(&prefabs_index);
    next_cache.prefabs_fp = effective_prefabs_fp;
    next_cache.prefabs = prefabs.clone();
    next_cache.prefabs_index = prefabs_index;

    let prefab_cs_refs: BTreeSet<String> = prefabs
        .as_ref()
        .map(|p| p.referenced_cs_types.clone())
        .unwrap_or_default();
    let mut unity_fp_h = FnvHasher::new();
    unity_fp_h.write_u64(fps.unity_fp);
    unity_fp_h.write_u64(hash_string_set(&prefab_cs_refs));
    let effective_unity_fp = unity_fp_h.finish();

    let mut new_cs_prefixes_found = false;
    let mut cached_cs_prefixes = prev_cache
        .as_ref()
        .map(|c| c.lua_cs_prefixes.clone())
        .unwrap_or_default();
    if is_unity_mode
        && let Some(ref c) = prev_cache
        && c.lua_fp != fps.lua_fp
    {
        if let Some(extra) = changed_lua_introduces_new_cs_prefix(
            workspace_root,
            &c.lua_file_stamps,
            &fps.lua_file_stamps,
            &cached_cs_prefixes,
        ) {
            new_cs_prefixes_found = true;
            cached_cs_prefixes.extend(extra);
        }
    }

    let (unity, unity_index) = if is_unity_mode {
        if let Some(ref c) = prev_cache
            && !new_cs_prefixes_found
            && c.unity_fp == effective_unity_fp
            && let Some(ref cached_unity) = c.unity
            && output_file_exists(&cached_unity.output_file)
        {
            cache_hits.push("unity".to_string());
            let mut rep = cached_unity.clone();
            rep.changed = false;
            (Some(rep), c.unity_index.clone())
        } else {
            any_recomputed = true;
            cached_cs_prefixes = collect_lua_referenced_cs_prefixes(workspace_root);
            let mut sub_index = SourceIndex::default();
            let rep = scan_unity_xlua_with_context(
                workspace_root,
                &unity_root_path,
                out_dir,
                detection.unity_version.as_deref(),
                &prefab_cs_refs,
                &known_class_names,
                &mut sub_index,
            )?;
            (Some(rep), sub_index)
        }
    } else {
        (None, SourceIndex::default())
    };
    source_index.merge_from(&unity_index);
    next_cache.lua_cs_prefixes = cached_cs_prefixes;
    next_cache.unity_fp = effective_unity_fp;
    next_cache.unity = unity.clone();
    next_cache.unity_index = unity_index;

    // 3. Offline Protocol (.proto / .sproto) & Config Table (Lua / JSON / CSV) indexers
    let (protos, protos_index) = if let Some(ref c) = prev_cache
        && c.protos_fp == fps.protos_fp
        && let Some(ref cached_protos) = c.protos
        && output_file_exists(&cached_protos.output_file)
    {
        cache_hits.push("protos".to_string());
        let mut rep = cached_protos.clone();
        rep.changed = false;
        (rep, c.protos_index.clone())
    } else {
        any_recomputed = true;
        let mut sub_index = SourceIndex::default();
        let rep = scan_protocols(workspace_root, out_dir, &mut sub_index)?;
        (rep, sub_index)
    };
    source_index.merge_from(&protos_index);
    next_cache.protos_fp = fps.protos_fp;
    next_cache.protos = Some(protos.clone());
    next_cache.protos_index = protos_index;

    let (configs, configs_index) = if let Some(ref c) = prev_cache
        && c.configs_fp == fps.configs_fp
        && let Some(ref cached_configs) = c.configs
        && output_file_exists(&cached_configs.output_file)
    {
        cache_hits.push("configs".to_string());
        let mut rep = cached_configs.clone();
        rep.changed = false;
        (rep, c.configs_index.clone())
    } else {
        any_recomputed = true;
        let mut sub_index = SourceIndex::default();
        let rep = scan_config_tables(
            workspace_root,
            out_dir,
            &rules_cfg.config_dirs,
            &mut sub_index,
        )?;
        (rep, sub_index)
    };
    source_index.merge_from(&configs_index);
    next_cache.configs_fp = fps.configs_fp;
    next_cache.configs = Some(configs.clone());
    next_cache.configs_index = configs_index;

    // 4. Configurable String-Key Framework Rules
    let mut sr_h = FnvHasher::new();
    sr_h.write_u64(fps.lua_fp);
    sr_h.write_u64(fps.rules_fp);
    let string_rules_fp = sr_h.finish();

    let (string_rules, string_rules_index) = if let Some(ref c) = prev_cache
        && c.string_rules_fp == string_rules_fp
        && let Some(ref cached_sr) = c.string_rules
        && output_file_exists(&cached_sr.output_file)
    {
        cache_hits.push("stringRules".to_string());
        let mut rep = cached_sr.clone();
        rep.changed = false;
        (rep, c.string_rules_index.clone())
    } else {
        any_recomputed = true;
        let mut sub_index = SourceIndex::default();
        let rep = synthesize_string_rules(
            workspace_root,
            out_dir,
            &rules_cfg,
            &oop.synthesized_classes,
            &mut sub_index,
        )?;
        (rep, sub_index)
    };
    source_index.merge_from(&string_rules_index);
    next_cache.string_rules_fp = string_rules_fp;
    next_cache.string_rules = Some(string_rules.clone());
    next_cache.string_rules_index = string_rules_index;

    // 5. Team-shared offline runtime snapshot fallback (`.emmy/runtime-snapshot.json`)
    let mut snap_h = FnvHasher::new();
    snap_h.write_u64(fps.snapshot_file_fp);
    snap_h.write_u64(hash_string_set(&known_class_names));
    let snapshot_fp = snap_h.finish();

    let (runtime_snapshot, snapshot_index) = if let Some(ref c) = prev_cache
        && c.snapshot_fp == snapshot_fp
        && let Some(ref cached_snap) = c.snapshot
        && output_file_exists(&cached_snap.output_file)
    {
        cache_hits.push("runtimeSnapshot".to_string());
        let mut rep = cached_snap.clone();
        rep.changed = false;
        (rep, c.snapshot_index.clone())
    } else {
        any_recomputed = true;
        let mut sub_index = SourceIndex::default();
        let rep = consume_runtime_snapshot(
            workspace_root,
            out_dir,
            &known_class_names,
            &mut sub_index,
        )?;
        (rep, sub_index)
    };
    source_index.merge_from(&snapshot_index);
    next_cache.snapshot_fp = snapshot_fp;
    next_cache.snapshot = Some(runtime_snapshot.clone());
    next_cache.snapshot_index = snapshot_index;

    // 6. Fast Pure-AST Call-Site Parameter Inference + Usage-Based Duck-Typing Inference
    let static_infer_fp = string_rules_fp;
    let static_infer = if !static_needs_recompute
        && let Some(ref c) = prev_cache
        && let Some(ref cached_si) = c.static_infer
    {
        cache_hits.push("staticInfer".to_string());
        let mut rep = cached_si.clone();
        rep.changed = false;
        rep
    } else {
        any_recomputed = true;
        let lfc = lua_file_cache.as_mut().unwrap();
        let mut ctx_h = FnvHasher::new();
        ctx_h.write_u64(fps.rules_fp);
        ctx_h.write_u64(hash_string_set(&known_class_names));
        let static_ctx_fp = ctx_h.finish();
        let ctx_changed = lfc.static_context_fp != static_ctx_fp;
        lfc.static_context_fp = static_ctx_fp;
        run_static_parameter_inference_incremental(
            workspace_root,
            out_dir,
            &oop.synthesized_classes,
            &rules_cfg,
            &fps.lua_file_stamps,
            &mut lfc.static_files,
            ctx_changed,
        )?
    };
    next_cache.static_infer_fp = static_infer_fp;
    next_cache.static_infer = Some(static_infer.clone());

    // 7. Write unified cross-language SourceIndex JSON & persist incremental caches
    //    Fast path: when every subsystem hit cache and source_index.json already exists,
    //    skip re-serializing multi-megabyte JSON files!
    let source_index_symbols = source_index.symbols.len() + source_index.string_targets.len();
    let source_index_changed = if !any_recomputed && out_dir.join("source_index.json").is_file() {
        false
    } else {
        source_index.write_to(out_dir)?
    };

    let mut emmyrc_written = false;
    if write_emmyrc_if_missing && !detection.has_emmyrc && !detection.has_luarc {
        let emmyrc_path = workspace_root.join(".emmyrc.json");
        let emmyrc_val = build_recommended_emmyrc(&detection);
        if let Ok(pretty) = serde_json::to_string_pretty(&emmyrc_val) {
            std::fs::write(emmyrc_path, format!("{}\n", pretty))?;
            emmyrc_written = true;
        }
    }

    if any_recomputed || !use_cache {
        let _ = next_cache.save(out_dir);
        if let Some(lfc) = lua_file_cache {
            let _ = lfc.save(out_dir);
        }
    }

    Ok(SyncMetaReport {
        detection,
        oop,
        static_infer,
        string_rules,
        unity,
        prefabs,
        protos,
        configs,
        runtime_snapshot,
        source_index_symbols,
        source_index_changed,
        emmyrc_written,
        cache_hits,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

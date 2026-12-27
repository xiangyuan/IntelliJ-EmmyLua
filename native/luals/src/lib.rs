pub mod config_scan;
pub mod dotnet_meta;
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

use serde::{Deserialize, Serialize};

use crate::config_scan::{ConfigScanReport, scan_config_tables};
use crate::oop_synth::{OopSynthConfig, OopSynthReport, synthesize_workspace_oop_with_index};
use crate::prefab_scan::{PrefabScanReport, scan_unity_prefabs};
use crate::project_detect::{ProjectDetectionReport, build_recommended_emmyrc, detect_project};
use crate::proto_scan::{ProtoScanReport, scan_protocols};
use crate::runtime_snapshot::{RuntimeSnapshotReport, consume_runtime_snapshot};
use crate::source_index::SourceIndex;
use crate::static_infer::{StaticInferReport, run_static_parameter_inference};
use crate::string_rules::{StringRulesReport, load_workspace_rules, synthesize_string_rules};
use crate::unity_scan::{UnityScanReport, scan_unity_xlua_with_index};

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
}

pub fn sync_workspace_metadata(
    workspace_root: &Path,
    out_dir: &Path,
    oop_config: &OopSynthConfig,
    force_unity: bool,
    write_emmyrc_if_missing: bool,
) -> Result<SyncMetaReport, std::io::Error> {
    let detection = detect_project(workspace_root);
    let rules_cfg = load_workspace_rules(workspace_root);
    let mut source_index = SourceIndex::default();
    let mut generated_meta_files: Vec<PathBuf> = Vec::new();

    // 1. Cross-file OOP class/field/method synthesis
    let oop = synthesize_workspace_oop_with_index(
        workspace_root,
        out_dir,
        oop_config,
        &mut source_index,
    )?;
    if let Some(p) = &oop.output_file {
        generated_meta_files.push(PathBuf::from(p));
    }

    // 2. Unity + xLua (.NET DLL + .cs source locations + *Wrap.cs + Prefab YAML UI nodes)
    //    Automatically uses enclosing `unity_root` when the user opens a Lua subfolder!
    let is_unity_mode = force_unity || detection.is_unity_project || detection.has_xlua;
    let unity_root_path = detection
        .unity_root
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.to_path_buf());
    let unity = if is_unity_mode {
        let rep = scan_unity_xlua_with_index(
            workspace_root,
            &unity_root_path,
            out_dir,
            detection.unity_version.as_deref(),
            &mut source_index,
        )?;
        if let Some(p) = &rep.output_file {
            generated_meta_files.push(PathBuf::from(p));
        }
        Some(rep)
    } else {
        None
    };

    let prefabs = if is_unity_mode {
        let rep = scan_unity_prefabs(workspace_root, &unity_root_path, out_dir, &mut source_index)?;
        if let Some(p) = &rep.output_file {
            generated_meta_files.push(PathBuf::from(p));
        }
        Some(rep)
    } else {
        None
    };

    // 3. Offline Protocol (.proto / .sproto) & Config Table (Lua / JSON / CSV) indexers
    let protos = scan_protocols(workspace_root, out_dir, &mut source_index)?;
    if let Some(p) = &protos.output_file {
        generated_meta_files.push(PathBuf::from(p));
    }

    let configs = scan_config_tables(
        workspace_root,
        out_dir,
        &rules_cfg.config_dirs,
        &mut source_index,
    )?;
    if let Some(p) = &configs.output_file {
        generated_meta_files.push(PathBuf::from(p));
    }

    // 4. Configurable String-Key Framework Rules (`GetMgr("Bag")`, `UIMgr:Open("MainPanel")`, events)
    let string_rules = synthesize_string_rules(
        workspace_root,
        out_dir,
        &rules_cfg,
        &oop.synthesized_classes,
        &mut source_index,
    )?;
    if let Some(p) = &string_rules.output_file {
        generated_meta_files.push(PathBuf::from(p));
    }

    // 5. Team-shared offline runtime snapshot fallback (`.emmy/runtime-snapshot.json`)
    let known_class_names: BTreeSet<String> = oop
        .synthesized_classes
        .iter()
        .map(|c| c.name.clone())
        .collect();
    let runtime_snapshot = consume_runtime_snapshot(
        workspace_root,
        out_dir,
        &known_class_names,
        &mut source_index,
    )?;
    if let Some(p) = &runtime_snapshot.output_file {
        generated_meta_files.push(PathBuf::from(p));
    }

    // 6. Fast Pure-AST Call-Site Parameter Inference + Usage-Based Duck-Typing Inference
    let static_infer = run_static_parameter_inference(
        workspace_root,
        out_dir,
        &oop.synthesized_classes,
        &rules_cfg,
    )?;

    // 7. Write unified cross-language SourceIndex JSON for IntelliJ Go-To-Definition redirector
    let source_index_symbols = source_index.symbols.len() + source_index.string_targets.len();
    let source_index_changed = source_index.write_to(out_dir)?;

    let mut emmyrc_written = false;
    if write_emmyrc_if_missing && !detection.has_emmyrc && !detection.has_luarc {
        let emmyrc_path = workspace_root.join(".emmyrc.json");
        let emmyrc_val = build_recommended_emmyrc(&detection);
        if let Ok(pretty) = serde_json::to_string_pretty(&emmyrc_val) {
            std::fs::write(emmyrc_path, format!("{}\n", pretty))?;
            emmyrc_written = true;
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
    })
}

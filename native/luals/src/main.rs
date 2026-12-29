use std::error::Error;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use emmy_luals::oop_synth::OopSynthConfig;
use emmy_luals::project_detect::{build_recommended_emmyrc, detect_project};
use emmy_luals::runtime_snapshot::merge_runtime_snapshot_file;
use emmy_luals::sync_workspace_metadata_with_options;
use emmy_luals::unity_scan::scan_unity_xlua;
use emmylua_ls::CmdArgs;

#[derive(Parser, Debug)]
#[command(
    name = "emmy_luals",
    version,
    about = "IntelliJ-EmmyLua Rust Language Server (emmylua_code_analysis + zero-annotation OOP, call-site/duck-typing, .NET DLL, proto, config, prefab & snapshot extensions)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print version and underlying analyzer metadata as JSON
    Info,
    /// Inspect workspace layout (Lua roots, .lua.txt, OOP factories, Unity/xLua)
    Detect {
        /// Workspace root directory
        workspace: PathBuf,
        /// Also include a recommended .emmyrc.json payload
        #[arg(long)]
        include_emmyrc: bool,
    },
    /// Synchronize all offline static metadata stubs & source_index.json into .emmy/generated
    SyncMeta {
        /// Workspace root directory
        workspace: PathBuf,
        /// Output directory for generated stubs (defaults to <workspace>/.emmy/generated)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Comma-separated custom OOP factory function names (e.g. class,BaseClass,Class)
        #[arg(long)]
        oop_factories: Option<String>,
        /// Force Unity/xLua C# + .NET DLL + Prefab scanner even if ProjectSettings is absent
        #[arg(long)]
        unity: bool,
        /// Write recommended .emmyrc.json if neither .emmyrc.json nor .luarc.json exists
        #[arg(long)]
        write_emmyrc: bool,
        /// Ignore incremental cache and force a full workspace metadata rebuild
        #[arg(long)]
        no_cache: bool,
    },
    /// Run standalone offline Unity/xLua .NET DLL + C# + *Wrap.cs scanner
    UnityScan {
        /// Workspace root directory
        workspace: PathBuf,
        /// Output directory (defaults to <workspace>/.emmy/generated)
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Merge an incoming CI/teammate runtime snapshot into .emmy/runtime-snapshot.json
    MergeSnapshot {
        /// Workspace root directory
        workspace: PathBuf,
        /// Path to incoming runtime snapshot JSON file
        snapshot: PathBuf,
    },
}

const CUSTOM_SUBCOMMANDS: &[&str] = &[
    "info",
    "detect",
    "sync-meta",
    "unity-scan",
    "merge-snapshot",
];

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Sync + Send>> {
    let raw_args: Vec<String> = std::env::args().collect();

    if let Some(first) = raw_args.get(1)
        && CUSTOM_SUBCOMMANDS.contains(&first.as_str())
    {
        let cli = Cli::parse_from(raw_args);
        run_extension_command(cli)?;
        return Ok(());
    }

    let ls_args = if raw_args.get(1).map(String::as_str) == Some("lsp") {
        let mut forwarded = Vec::with_capacity(raw_args.len() - 1);
        forwarded.push(raw_args[0].clone());
        forwarded.extend_from_slice(&raw_args[2..]);
        forwarded
    } else {
        raw_args
    };

    // Guard against orphaned 100%-CPU LSP processes if the parent IDE crashes or restarts
    spawn_parent_exit_watchdog();

    let cmd_args = <CmdArgs as emmylua_ls::Parser>::parse_from(ls_args);
    emmylua_ls::run_ls(cmd_args).await?;
    Ok(())
}

fn run_extension_command(cli: Cli) -> Result<(), Box<dyn Error + Sync + Send>> {
    match cli.command {
        Command::Info => {
            let info = serde_json::json!({
                "name": env!("CARGO_PKG_NAME"),
                "version": env!("CARGO_PKG_VERSION"),
                "analyzer": "emmylua_code_analysis 0.25.1",
                "lsp": "emmylua_ls 0.25.1",
                "extensions": [
                    "oop_synth_cross_file",
                    "static_call_site_infer",
                    "static_duck_typing",
                    "string_key_rules",
                    "dotnet_dll_metadata",
                    "unity_xlua_scan",
                    "unity_prefab_yaml",
                    "proto_sproto_scan",
                    "config_table_schema",
                    "runtime_snapshot",
                    "incremental_meta_cache",
                    "cs_xml_hover_docs",
                    "string_rule_auto_discovery",
                    "cross_lang_source_index"
                ]
            });
            println!("{}", serde_json::to_string_pretty(&info)?);
        }
        Command::Detect {
            workspace,
            include_emmyrc,
        } => {
            let report = detect_project(&workspace);
            if include_emmyrc {
                let payload = serde_json::json!({
                    "detection": report,
                    "recommendedEmmyrc": build_recommended_emmyrc(&report)
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
        Command::SyncMeta {
            workspace,
            out,
            oop_factories,
            unity,
            write_emmyrc,
            no_cache,
        } => {
            let out_dir = out.unwrap_or_else(|| workspace.join(".emmy").join("generated"));
            let mut oop_cfg = OopSynthConfig::default();
            if let Some(factories) = oop_factories {
                let parsed: Vec<String> = factories
                    .split([',', ';'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                if !parsed.is_empty() {
                    oop_cfg.factory_names = parsed;
                }
            }
            let report = sync_workspace_metadata_with_options(
                &workspace,
                &out_dir,
                &oop_cfg,
                unity,
                write_emmyrc,
                !no_cache,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::UnityScan { workspace, out } => {
            let out_dir = out.unwrap_or_else(|| workspace.join(".emmy").join("generated"));
            let report = scan_unity_xlua(&workspace, &out_dir)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::MergeSnapshot {
            workspace,
            snapshot,
        } => {
            let merged = merge_runtime_snapshot_file(&workspace, &snapshot)?;
            let summary = serde_json::json!({
                "merged": true,
                "globals": merged.globals.len(),
                "classes": merged.classes.len(),
                "functions": merged.functions.len()
            });
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn spawn_parent_exit_watchdog() {
    unsafe extern "C" {
        fn getppid() -> i32;
    }
    let initial_ppid = unsafe { getppid() };
    if initial_ppid <= 1 {
        return;
    }
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let cur_ppid = unsafe { getppid() };
            if cur_ppid <= 1 || cur_ppid != initial_ppid {
                std::process::exit(0);
            }
        }
    });
}

#[cfg(not(unix))]
fn spawn_parent_exit_watchdog() {}

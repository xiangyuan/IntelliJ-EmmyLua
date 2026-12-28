use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use hao::Module;
use hao::dotnet::entries::{TypeDef, TypeDefOrRef, TypeKind};
use hao::dotnet::md::streams::tables_stream::{FieldFlags, MethodFlags, ParamFlags, TypeAttributes};
use hao::dotnet::signature::{PrimitiveType, TypeSig};
use walkdir::WalkDir;

use crate::unity_scan::{CsMethodOverload, CsTypeMeta, is_valid_ident, sanitize_lua_param_name};

const UNITY_CORE_DLL_NAMES: &[&str] = &[
    "UnityEngine.CoreModule.dll",
    "UnityEngine.UI.dll",
    "UnityEngine.UIModule.dll",
    "UnityEngine.UIElementsModule.dll",
    "UnityEngine.PhysicsModule.dll",
    "UnityEngine.Physics2DModule.dll",
    "UnityEngine.AnimationModule.dll",
    "UnityEngine.AudioModule.dll",
    "UnityEngine.InputLegacyModule.dll",
    "UnityEngine.InputSystem.dll",
    "UnityEngine.ParticleSystemModule.dll",
    "UnityEngine.AssetBundleModule.dll",
    "UnityEngine.UnityWebRequestModule.dll",
    "UnityEngine.TextRenderingModule.dll",
    "UnityEngine.ImageConversionModule.dll",
    "UnityEngine.JSONSerializeModule.dll",
    "UnityEngine.ScreenCaptureModule.dll",
    "Unity.TextMeshPro.dll",
];

#[derive(Debug, Default, Clone)]
pub struct DotnetScanStats {
    pub scanned_dlls: usize,
    pub extracted_types: usize,
    pub unity_managed_dir: Option<String>,
}

/// Discovers Unity project script assemblies (`Library/ScriptAssemblies/*.dll`),
/// project plugin DLLs, and local Unity Editor Managed DLLs (matched via `unity_version`),
/// parsing them purely in Rust via ECMA-335 metadata (`hao`) with zero Unity Editor or .NET SDK dependency.
pub fn scan_unity_dotnet_assemblies(
    unity_root: &Path,
    unity_version: Option<&str>,
    referenced_cs_namespaces: &BTreeSet<String>,
    types: &mut BTreeMap<String, CsTypeMeta>,
) -> DotnetScanStats {
    let mut stats = DotnetScanStats::default();
    let mut dll_paths: Vec<(PathBuf, bool)> = Vec::new(); // (path, is_core_unity_filter)

    // 1. Project compiled assemblies under Library/ScriptAssemblies/*.dll
    let script_assemblies_dir = unity_root.join("Library").join("ScriptAssemblies");
    if script_assemblies_dir.is_dir()
        && let Ok(entries) = std::fs::read_dir(&script_assemblies_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !name.ends_with(".dll") {
                continue;
            }
            if is_skipped_script_assembly(name, referenced_cs_namespaces) {
                continue;
            }
            let is_unity_dll = name.starts_with("Unity.") || name.starts_with("UnityEngine.");
            dll_paths.push((path, is_unity_dll));
        }
    }

    // 2. Managed UnityEngine DLLs from local Unity Hub installation (if present)
    if let Some(managed_dir) = find_unity_managed_dir(unity_version) {
        stats.unity_managed_dir = Some(managed_dir.to_string_lossy().to_string());
        for dll_name in UNITY_CORE_DLL_NAMES {
            let candidate = managed_dir.join(dll_name);
            if candidate.is_file() {
                dll_paths.push((candidate, true));
            }
            let engine_sub = managed_dir.join("UnityEngine").join(dll_name);
            if engine_sub.is_file() {
                dll_paths.push((engine_sub, true));
            }
        }
    }

    // 3. HybridCLR / Puerts / HotUpdate compiled hot-reload DLL directories (Unity 2022 / 6000)
    for hotupdate_rel in [
        PathBuf::from("HybridCLRData").join("HotUpdateDlls"),
        PathBuf::from("Assets").join("HotUpdateDlls"),
        PathBuf::from("Assets").join("HotfixDlls"),
    ] {
        let hot_dir = unity_root.join(hotupdate_rel);
        if !hot_dir.is_dir() {
            continue;
        }
        // Avoid scanning duplicate platform folders: prefer the first platform dir that has DLLs
        let mut seen_stem_in_hot = BTreeSet::new();
        for entry in WalkDir::new(&hot_dir).max_depth(3).into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !fname.ends_with(".dll") {
                continue;
            }
            if is_skipped_script_assembly(fname, referenced_cs_namespaces) {
                continue;
            }
            if seen_stem_in_hot.insert(fname.to_ascii_lowercase()) {
                dll_paths.push((path.to_path_buf(), false));
            }
        }
    }

    // 4. Project-local managed plugin DLLs under Assets/Plugins (excluding Editor/native)
    let plugins_dir = unity_root.join("Assets").join("Plugins");
    if plugins_dir.is_dir() {
        for entry in WalkDir::new(&plugins_dir).max_depth(4).into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("dll") {
                continue;
            }
            let pstr = path.to_string_lossy();
            if pstr.contains("/Editor/") || pstr.contains("\\Editor\\") {
                continue;
            }
            if let Some(fname) = path.file_name().and_then(|s| s.to_str())
                && is_noisy_plugin_dll(fname, referenced_cs_namespaces)
            {
                continue;
            }
            dll_paths.push((path.to_path_buf(), false));
        }
    }

    let mut seen_paths = BTreeSet::new();
    for (dll_path, filter_unity_ns) in dll_paths {
        if !seen_paths.insert(dll_path.clone()) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&dll_path) else {
            continue;
        };
        if let Ok(count) = parse_dotnet_dll_bytes(&bytes, filter_unity_ns, types) {
            stats.scanned_dlls += 1;
            stats.extracted_types += count;
        }
    }

    stats
}

/// Parses raw ECMA-335 `.dll` bytes directly into `CsTypeMeta` entries.
pub fn parse_dotnet_dll_bytes(
    bytes: &[u8],
    filter_unity_ns: bool,
    types: &mut BTreeMap<String, CsTypeMeta>,
) -> Result<usize, String> {
    let module = Module::from_bytes(bytes).map_err(|e| format!("{:?}", e))?;
    let mut count = 0usize;

    for ty_entry in module.all_types() {
        let ty = ty_entry.get();
        if !is_exportable_typedef(&ty, filter_unity_ns) {
            continue;
        }
        let Some(full_name) = format_typedef_full_name(&ty) else {
            continue;
        };

        let kind = ty.kind();
        let is_enum = kind == TypeKind::Enum;
        let base_type = ty.extends.as_ref().and_then(format_base_type_ref);

        let meta = types
            .entry(full_name.clone())
            .or_insert_with(|| CsTypeMeta {
                full_name: full_name.clone(),
                base_type: base_type.clone(),
                is_enum,
                ..Default::default()
            });

        if meta.base_type.is_none() {
            meta.base_type = base_type;
        }
        meta.is_enum = meta.is_enum || is_enum;

        if is_enum {
            for field_entry in &ty.fields {
                let field = field_entry.get();
                if field.flags.contains(FieldFlags::Static)
                    && is_public_field(field.flags)
                    && is_valid_ident(&field.name)
                {
                    meta.static_fields
                        .insert(field.name.clone(), format!("CS.{}", full_name));
                }
            }
            count += 1;
            continue;
        }

        // Public fields
        for field_entry in &ty.fields {
            let field = field_entry.get();
            if field.flags.contains(FieldFlags::SpecialName)
                || field.flags.contains(FieldFlags::RTSpecialName)
                || !is_public_field(field.flags)
                || !is_valid_ident(&field.name)
            {
                continue;
            }
            let lua_ty = map_typesig_to_lua(&field.signature.ty);
            if field.flags.contains(FieldFlags::Static) {
                meta.static_fields.insert(field.name.clone(), lua_ty);
            } else {
                meta.fields.insert(field.name.clone(), lua_ty);
            }
        }

        // Public properties (skip indexers with parameters)
        for prop_entry in &ty.properties {
            let prop = prop_entry.get();
            if !prop.signature.params.is_empty() || !is_valid_ident(&prop.name) {
                continue;
            }
            let getter_info = prop.getter.as_ref().map(|g| {
                let gm = g.get();
                (is_public_method(gm.flags), gm.flags.contains(MethodFlags::Static))
            });
            let setter_info = prop.setter.as_ref().map(|s| {
                let sm = s.get();
                (is_public_method(sm.flags), sm.flags.contains(MethodFlags::Static))
            });
            let is_pub = getter_info.map(|(p, _)| p).unwrap_or(false)
                || setter_info.map(|(p, _)| p).unwrap_or(false);
            if !is_pub {
                continue;
            }
            let is_static = getter_info
                .map(|(_, st)| st)
                .or_else(|| setter_info.map(|(_, st)| st))
                .unwrap_or(false);
            let lua_ty = map_typesig_to_lua(&prop.signature.ty);
            if is_static {
                meta.static_fields.insert(prop.name.clone(), lua_ty);
            } else {
                meta.fields.insert(prop.name.clone(), lua_ty);
            }
        }

        // Public constructors & methods (preserving overloads and real parameter names!)
        for method_entry in &ty.methods {
            let method = method_entry.get();
            if !is_public_method(method.flags) {
                continue;
            }

            // Public instance constructors -> `@overload fun(...): CS.Type`
            if method.name == ".ctor" && !method.flags.contains(MethodFlags::Static) {
                let params = extract_method_params(&method);
                let overload = CsMethodOverload {
                    params,
                    return_type: Some(format!("CS.{}", full_name)),
                };
                if !meta.constructors.contains(&overload) && meta.constructors.len() < 8 {
                    meta.constructors.push(overload);
                }
                continue;
            }

            if method.flags.contains(MethodFlags::SpecialName)
                || method.flags.contains(MethodFlags::RTSpecialName)
                || !method.generic_params.is_empty()
                || !is_valid_ident(&method.name)
            {
                continue;
            }

            let params = extract_method_params(&method);
            let return_type = match &method.signature.ret {
                TypeSig::Primitive(PrimitiveType::Void) => None,
                other => Some(map_typesig_to_lua(other)),
            };
            let overload = CsMethodOverload {
                params,
                return_type,
            };

            let target_map = if method.flags.contains(MethodFlags::Static) {
                &mut meta.static_methods
            } else {
                &mut meta.methods
            };
            let list = target_map.entry(method.name.clone()).or_default();
            if !list.contains(&overload) && list.len() < 8 {
                list.push(overload);
            }
        }

        count += 1;
    }

    Ok(count)
}

fn extract_method_params(method: &hao::dotnet::entries::Method) -> Vec<(String, String)> {
    let mut param_names: BTreeMap<u16, (String, bool)> = BTreeMap::new();
    for p_entry in &method.params {
        let p = p_entry.get();
        if p.sequence > 0 {
            let optional = p.flags.contains(ParamFlags::Optional)
                || p.flags.contains(ParamFlags::HasDefault);
            param_names.insert(p.sequence, (p.name.clone(), optional));
        }
    }

    let mut out = Vec::with_capacity(method.signature.params.len());
    for (idx, sig) in method.signature.params.iter().enumerate() {
        let seq = (idx + 1) as u16;
        let (raw_name, optional) = param_names
            .get(&seq)
            .cloned()
            .unwrap_or_else(|| (format!("arg{}", idx), false));
        let clean_name = if is_valid_ident(&raw_name) {
            sanitize_lua_param_name(&raw_name)
        } else {
            format!("arg{}", idx)
        };
        let final_name = if optional {
            format!("{}?", clean_name)
        } else {
            clean_name
        };
        out.push((final_name, map_typesig_to_lua(sig)));
    }
    out
}

fn map_typesig_to_lua(sig: &TypeSig) -> String {
    match sig {
        TypeSig::Primitive(p) => match p {
            PrimitiveType::Void => "nil".to_string(),
            PrimitiveType::Boolean => "boolean".to_string(),
            PrimitiveType::Char | PrimitiveType::String => "string".to_string(),
            PrimitiveType::I1
            | PrimitiveType::U1
            | PrimitiveType::I2
            | PrimitiveType::U2
            | PrimitiveType::I4
            | PrimitiveType::U4
            | PrimitiveType::I8
            | PrimitiveType::U8
            | PrimitiveType::I
            | PrimitiveType::U => "integer".to_string(),
            PrimitiveType::R4 | PrimitiveType::R8 => "number".to_string(),
            PrimitiveType::Object | PrimitiveType::TypedByRef => "any".to_string(),
        },
        TypeSig::Class(tdr) | TypeSig::ValueType(tdr) => {
            let full = tdr.full_name().replace('/', ".");
            if full == "System.Object" || full == "XLua.LuaTable" {
                "any".to_string()
            } else if full == "System.Action" || full == "XLua.LuaFunction" {
                "function".to_string()
            } else if full.contains('`') {
                "any".to_string()
            } else {
                format!("CS.{}", full)
            }
        }
        TypeSig::SzArray(elem) => format!("{}[]", map_typesig_to_lua(elem)),
        TypeSig::Array { element, .. } => format!("{}[]", map_typesig_to_lua(element)),
        TypeSig::ByRef(inner) | TypeSig::Pinned(inner) | TypeSig::Ptr(inner) => {
            map_typesig_to_lua(inner)
        }
        TypeSig::Modified { ty, .. } => map_typesig_to_lua(ty),
        TypeSig::GenericInst { generic, args } => {
            let base_name = match generic.as_ref() {
                TypeSig::Class(tdr) | TypeSig::ValueType(tdr) => tdr.full_name(),
                _ => String::new(),
            };
            if base_name == "System.Nullable`1" && args.len() == 1 {
                return format!("{}?", map_typesig_to_lua(&args[0]));
            }
            if (base_name == "System.Collections.Generic.List`1"
                || base_name == "System.Collections.Generic.IList`1"
                || base_name == "System.Collections.Generic.IEnumerable`1"
                || base_name == "System.Collections.Generic.HashSet`1")
                && args.len() == 1
            {
                return format!("{}[]", map_typesig_to_lua(&args[0]));
            }
            if (base_name == "System.Collections.Generic.Dictionary`2"
                || base_name == "System.Collections.Generic.IDictionary`2")
                && args.len() == 2
            {
                return format!(
                    "table<{}, {}>",
                    map_typesig_to_lua(&args[0]),
                    map_typesig_to_lua(&args[1])
                );
            }
            if base_name.starts_with("System.Action`") || base_name.starts_with("System.Func`") {
                return "function".to_string();
            }
            "any".to_string()
        }
        TypeSig::FnPtr(_) => "function".to_string(),
        TypeSig::Var(_) | TypeSig::MVar(_) => "any".to_string(),
    }
}

fn is_exportable_typedef(ty: &TypeDef, filter_unity_ns: bool) -> bool {
    let vis = ty.flags & TypeAttributes::VisibilityMask;
    if vis != TypeAttributes::Public && vis != TypeAttributes::NestedPublic {
        return false;
    }
    if !ty.generic_params.is_empty()
        || ty.name.contains('`')
        || ty.name.starts_with('<')
        || ty.name == "<Module>"
    {
        return false;
    }
    if ty.kind() == TypeKind::Delegate {
        return false;
    }
    if ty.namespace.starts_with("UnityEditor") {
        return false;
    }
    if filter_unity_ns {
        let ns = ty.namespace.as_str();
        let allowed = ns == "UnityEngine"
            || ns == "UnityEngine.UI"
            || ns == "UnityEngine.EventSystems"
            || ns == "UnityEngine.Events"
            || ns == "UnityEngine.SceneManagement"
            || ns == "UnityEngine.Networking"
            || ns == "TMPro";
        if !allowed || ty.name.starts_with("Internal") {
            return false;
        }
    }
    true
}

fn format_typedef_full_name(ty: &TypeDef) -> Option<String> {
    let raw = ty.full_name().replace(['/', '+'], ".");
    if raw.is_empty() || raw.contains('`') || raw.contains('<') {
        return None;
    }
    if !raw.split('.').all(is_valid_ident) {
        return None;
    }
    Some(raw)
}

fn format_base_type_ref(tdr: &TypeDefOrRef) -> Option<String> {
    let raw = tdr.full_name().replace(['/', '+'], ".");
    if matches!(
        raw.as_str(),
        "" | "System.Object" | "System.ValueType" | "System.Enum" | "System.MulticastDelegate"
    ) || raw.contains('`')
        || raw.contains('<')
    {
        return None;
    }
    if !raw.split('.').all(is_valid_ident) {
        return None;
    }
    Some(raw)
}

fn is_public_field(flags: FieldFlags) -> bool {
    (flags & FieldFlags::FieldAccessMask) == FieldFlags::Public
}

fn is_public_method(flags: MethodFlags) -> bool {
    (flags & MethodFlags::MemberAccessMask) == MethodFlags::Public
}

fn is_skipped_script_assembly(name: &str, referenced_cs_namespaces: &BTreeSet<String>) -> bool {
    if name == "Assembly-CSharp.dll"
        || name == "Assembly-CSharp-firstpass.dll"
        || name == "UnityEngine.UI.dll"
        || name == "Unity.TextMeshPro.dll"
    {
        return false;
    }
    if name.contains("Editor")
        || name.contains("Test")
        || name.contains("BuildTool")
        || name.starts_with("cn.lys.aibridge")
        || name.starts_with("Unity.VisualScripting")
        || name.starts_with("Unity.Rider")
        || name.starts_with("Unity.VSCode")
        || name.starts_with("Unity.PlasticSCM")
        || name.starts_with("Unity.Burst")
        || name.starts_with("Unity.Collections")
        || name.starts_with("Unity.Mathematics")
        || name.starts_with("Unity.Services")
        || name.starts_with("Unity.Timeline")
        || name.starts_with("Unity.Addressables")
        || name.starts_with("Unity.ResourceManager")
        || name.starts_with("Unity.ScriptableBuildPipeline")
        || name.starts_with("com.unity.")
        || name.starts_with("com.bytedance.")
    {
        return true;
    }
    // Always keep common Unity 2022/6000 hot-update & scripting bridge assemblies
    // (Assembly-CSharp, HybridCLR HotUpdate/Hotfix, Puerts, xLua, Game/Engine/Core/UI/Logic).
    let lower_name = name.to_ascii_lowercase();
    let is_priority_game_assembly = lower_name.starts_with("assembly-csharp")
        || lower_name.contains("hotupdate")
        || lower_name.contains("hotfix")
        || lower_name.contains("hybridclr")
        || lower_name.contains("puerts")
        || lower_name.contains("xlua")
        || lower_name.starts_with("game")
        || lower_name.starts_with("engine")
        || lower_name.starts_with("logic")
        || lower_name.starts_with("client")
        || lower_name.starts_with("framework")
        || lower_name.starts_with("core")
        || lower_name.starts_with("common")
        || lower_name.starts_with("shared")
        || lower_name.starts_with("ui.");
    if is_priority_game_assembly {
        return false;
    }

    // If we know the project's Lua `CS.*` namespaces, only load extra third-party script assemblies
    // whose stem matches a referenced namespace (e.g. Spine, DOTween, Cinemachine, etc.)
    if !referenced_cs_namespaces.is_empty() {
        let referenced = referenced_cs_namespaces.iter().any(|ns| {
            let root = ns.split('.').next().unwrap_or(ns).to_ascii_lowercase();
            root.len() >= 2 && lower_name.contains(&root)
        });
        if !referenced {
            return true;
        }
    }
    false
}

fn is_noisy_plugin_dll(name: &str, referenced_cs_namespaces: &BTreeSet<String>) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("editor") || lower.contains("test") || lower.contains("roslyn") {
        return true;
    }
    // Always keep popular Unity Lua/JS/HotUpdate bridged runtime plugins
    if lower.contains("dotween")
        || lower.contains("spine")
        || lower.contains("puerts")
        || lower.contains("hybridclr")
        || lower.contains("xlua")
        || lower.contains("hotupdate")
        || lower.contains("hotfix")
    {
        return false;
    }
    if !referenced_cs_namespaces.is_empty() {
        let referenced = referenced_cs_namespaces.iter().any(|ns| {
            let root = ns.split('.').next().unwrap_or(ns).to_ascii_lowercase();
            root.len() >= 2 && lower.contains(&root)
        });
        if !referenced {
            return true;
        }
    }
    false
}

fn find_unity_managed_dir(unity_version: Option<&str>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(env_dir) = std::env::var("UNITY_MANAGED_DIR") {
        candidates.push(PathBuf::from(env_dir));
    }

    if let Some(ver) = unity_version {
        if let Ok(hub_root) = std::env::var("UNITY_HUB_EDITOR_DIR") {
            let base = PathBuf::from(hub_root).join(ver);
            candidates.push(base.join("Unity.app/Contents/Managed"));
            candidates.push(base.join("Editor/Data/Managed"));
        }
        // macOS Unity Hub (supports Unity 2020/2021/2022/6000.x)
        candidates.push(PathBuf::from(format!(
            "/Applications/Unity/Hub/Editor/{}/Unity.app/Contents/Managed",
            ver
        )));
        // Windows Unity Hub (C: and D: drives)
        candidates.push(PathBuf::from(format!(
            "C:/Program Files/Unity/Hub/Editor/{}/Editor/Data/Managed",
            ver
        )));
        candidates.push(PathBuf::from(format!(
            "D:/Program Files/Unity/Hub/Editor/{}/Editor/Data/Managed",
            ver
        )));
        // Linux Unity Hub
        if let Ok(home) = std::env::var("HOME") {
            candidates.push(PathBuf::from(format!(
                "{}/Unity/Hub/Editor/{}/Editor/Data/Managed",
                home, ver
            )));
        }
    }

    candidates.into_iter().find(|p| p.is_dir())
}

use emmylua_code_analysis::{
    EmmyrcFilenameConvention, LuaSemanticDeclId, LuaType, ModuleInfo, check_module_visibility,
};
use emmylua_parser::{LuaAstNode, LuaNameExpr};
use lsp_types::{CompletionItem, Position};

use crate::{
    handlers::{
        command::make_auto_require,
        completion::{
            add_completions::get_completion_kind, completion_builder::CompletionBuilder,
            completion_data::CompletionData,
        },
    },
    util::{file_name_convert, module_name_convert},
};

use super::{CompletionProvider, ProviderDecision};

pub struct AutoRequireProvider;

impl CompletionProvider for AutoRequireProvider {
    fn name(&self) -> &'static str {
        "auto_require"
    }

    fn supports(&self, builder: &CompletionBuilder) -> bool {
        builder.semantic_model.get_emmyrc().completion.auto_require
            && builder
                .trigger_token
                .parent()
                .and_then(LuaNameExpr::cast)
                .is_some()
    }

    fn complete(&self, builder: &mut CompletionBuilder) -> ProviderDecision {
        if complete_provider(builder).is_some() {
            ProviderDecision::Continue
        } else {
            ProviderDecision::NoMatch
        }
    }
}

fn complete_provider(builder: &mut CompletionBuilder) -> Option<()> {
    if builder.is_cancelled() {
        return None;
    }

    let enable = builder.semantic_model.get_emmyrc().completion.auto_require;
    if !enable {
        return None;
    }

    let name_expr = LuaNameExpr::cast(builder.trigger_token.parent()?)?;
    // optimize for large project: defer cross-workspace auto-require until at least 2 chars
    // so 1-letter typing (`g`, `s`) never serializes thousands of unrelated module members!
    let prefix = name_expr.get_name_text()?.to_lowercase();
    if prefix.len() < 2 {
        builder.is_incomplete = true;
        return Some(());
    }

    const MAX_AUTO_REQUIRE_ITEMS: usize = 120;
    let emmyrc = builder.semantic_model.get_emmyrc();
    let file_conversion = emmyrc.completion.auto_require_naming_convention;
    let version_number = emmyrc.runtime.version.to_lua_version_number();
    let file_id = builder.semantic_model.get_file_id();
    let module_index = builder.semantic_model.get_db().get_module_index();
    let module_infos = module_index.get_module_infos();
    let range = builder.trigger_token.text_range();
    let document = builder.semantic_model.get_document();
    let lsp_position = document.to_lsp_range(range)?.start;

    let mut completions = Vec::new();
    let mut non_matching_modules = Vec::new();
    let mut truncated = false;

    // Pass 1: Fast direct module-name matches (zero member_infos lookups!)
    for module_info in module_infos {
        if builder.is_cancelled() {
            return None;
        }
        if module_info.is_visible(&version_number)
            && module_info.file_id != file_id
            && module_info.export_type.is_some()
            && !module_index.is_std(&module_info.file_id)
        {
            if completions.len() >= MAX_AUTO_REQUIRE_ITEMS {
                truncated = true;
                break;
            }
            let matched = add_direct_module_completion_item(
                builder,
                &prefix,
                module_info,
                file_conversion,
                lsp_position,
                &mut completions,
            );
            if !matched && prefix.len() >= 3 {
                non_matching_modules.push(module_info);
            }
        }
    }

    // Pass 2: Exported module members only when prefix >= 3 chars and cap hasn't been reached
    if prefix.len() >= 3 && completions.len() < MAX_AUTO_REQUIRE_ITEMS {
        for module_info in non_matching_modules {
            if builder.is_cancelled() {
                return None;
            }
            if completions.len() >= MAX_AUTO_REQUIRE_ITEMS {
                truncated = true;
                break;
            }
            add_completion_item_by_type(
                builder,
                &prefix,
                module_info,
                file_conversion,
                lsp_position,
                &mut completions,
                MAX_AUTO_REQUIRE_ITEMS,
            );
        }
    } else if prefix.len() < 3 {
        truncated = true;
    }

    if truncated {
        builder.is_incomplete = true;
    }

    for completion in completions {
        builder.add_completion_item(completion);
    }

    Some(())
}

fn add_direct_module_completion_item(
    builder: &CompletionBuilder,
    prefix: &str,
    module_info: &ModuleInfo,
    file_conversion: EmmyrcFilenameConvention,
    position: Position,
    completions: &mut Vec<CompletionItem>,
) -> bool {
    let completion_name = module_name_convert(module_info, file_conversion);
    if !completion_name.to_lowercase().starts_with(prefix) {
        return false;
    }

    if !check_module_visibility(&builder.semantic_model, module_info).unwrap_or(false) {
        return true;
    }

    if builder.env_duplicate_name.contains(&completion_name) {
        return true;
    }

    let data = if let Some(property_id) = &module_info.semantic_id {
        CompletionData::from_property_owner_id(builder, property_id.clone())
    } else {
        None
    };
    let completion_item = CompletionItem {
        label: completion_name.clone(),
        kind: Some(lsp_types::CompletionItemKind::MODULE),
        label_details: Some(lsp_types::CompletionItemLabelDetails {
            detail: Some(format!("    (in {})", module_info.full_module_name)),
            ..Default::default()
        }),
        command: Some(make_auto_require(
            "",
            builder.semantic_model.get_file_id(),
            module_info.file_id,
            position,
            completion_name,
            None,
        )),
        data,
        ..Default::default()
    };

    completions.push(completion_item);
    true
}

fn add_completion_item_by_type(
    builder: &CompletionBuilder,
    prefix: &str,
    module_info: &ModuleInfo,
    file_conversion: EmmyrcFilenameConvention,
    position: Position,
    completions: &mut Vec<CompletionItem>,
    max_items: usize,
) -> Option<()> {
    if !module_info.has_export_type() || completions.len() >= max_items {
        return None;
    }
    if !check_module_visibility(&builder.semantic_model, module_info).unwrap_or(false) {
        return None;
    }

    if let Some(export_type) = &module_info.export_type {
        match export_type {
            LuaType::TableConst(_) | LuaType::Def(_) => {
                let member_infos = builder.semantic_model.get_member_infos(export_type)?;
                for member_info in member_infos {
                    if completions.len() >= max_items {
                        break;
                    }
                    let key_name = file_name_convert(
                        &member_info.key.to_path(),
                        &member_info.typ,
                        file_conversion,
                    );
                    match member_info.typ {
                        LuaType::Def(_) => {}
                        LuaType::Signature(_) => {}
                        LuaType::DocFunction(_) => {}
                        LuaType::Ref(_) => {}
                        _ => {
                            continue;
                        }
                    }

                    if key_name.to_lowercase().starts_with(prefix) {
                        if builder.env_duplicate_name.contains(&key_name) {
                            continue;
                        }

                        let data = if let Some(property_owner_id) = &member_info.property_owner_id {
                            let is_visible = builder.semantic_model.is_semantic_visible(
                                builder.trigger_token.clone(),
                                property_owner_id.clone(),
                            );
                            if !is_visible {
                                continue;
                            }
                            CompletionData::from_property_owner_id(
                                builder,
                                property_owner_id.clone(),
                            )
                        } else {
                            None
                        };

                        let completion_item = CompletionItem {
                            label: key_name.clone(),
                            kind: Some(get_completion_kind(&member_info.typ)),
                            label_details: Some(lsp_types::CompletionItemLabelDetails {
                                detail: Some(format!("    (in {})", module_info.full_module_name)),
                                ..Default::default()
                            }),
                            command: Some(make_auto_require(
                                "",
                                builder.semantic_model.get_file_id(),
                                module_info.file_id,
                                position,
                                key_name,
                                Some(member_info.key.to_path().to_string()),
                            )),
                            data,
                            ..Default::default()
                        };

                        completions.push(completion_item);
                    }
                }
            }
            LuaType::Signature(_) => {
                let semantic_id = module_info.semantic_id.as_ref()?;
                if let LuaSemanticDeclId::LuaDecl(decl_id) = semantic_id {
                    let decl = builder
                        .semantic_model
                        .get_db()
                        .get_decl_index()
                        .get_decl(&decl_id)?;
                    let name = decl.get_name();
                    if name.to_lowercase().starts_with(prefix) {
                        if builder.env_duplicate_name.contains(name) {
                            return None;
                        }

                        let completion_item = CompletionItem {
                            label: name.to_string(),
                            kind: Some(get_completion_kind(&export_type)),
                            label_details: Some(lsp_types::CompletionItemLabelDetails {
                                detail: Some(format!("    (in {})", module_info.full_module_name)),
                                ..Default::default()
                            }),
                            command: Some(make_auto_require(
                                "",
                                builder.semantic_model.get_file_id(),
                                module_info.file_id,
                                position,
                                name.to_string(),
                                None,
                            )),
                            ..Default::default()
                        };

                        completions.push(completion_item);
                    }
                }
            }
            _ => {}
        }
    }
    Some(())
}

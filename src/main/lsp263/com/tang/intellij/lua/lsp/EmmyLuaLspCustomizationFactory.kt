package com.tang.intellij.lua.lsp

import com.intellij.openapi.project.Project
import com.intellij.platform.lsp.api.customization.LspCustomization
import com.intellij.platform.lsp.api.customization.LspInheritanceMarkersCustomizer
import com.intellij.platform.lsp.api.customization.LspInheritanceMarkersDisabled

/**
 * Inheritance, override, subclass, Unity Prefab, and C# -> Lua entrypoint gutter icons are
 * provided directly by `LuaUnityGutterLineMarkerProvider` (using `source_index.json`), so we
 * disable platform `LspInheritanceMarkersSupport` to avoid unsupported `prepareTypeHierarchy`
 * requests against `emmylua_ls 0.25.1` and prevent duplicate gutter icons.
 */
internal fun createEmmyLuaLspCustomization(project: Project): LspCustomization {
    return object : EmmyLuaLspCustomization(project) {
        override val inheritanceMarkersCustomizer: LspInheritanceMarkersCustomizer =
            LspInheritanceMarkersDisabled
    }
}

package com.tang.intellij.lua.lsp

import com.intellij.openapi.project.Project
import com.intellij.platform.lsp.api.customization.LspCustomization

internal fun createEmmyLuaLspCustomization(project: Project): LspCustomization {
    return EmmyLuaLspCustomization(project)
}

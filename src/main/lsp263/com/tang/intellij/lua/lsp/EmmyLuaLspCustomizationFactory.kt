package com.tang.intellij.lua.lsp

import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.platform.lsp.api.customization.LspCustomization
import com.intellij.platform.lsp.api.customization.LspInheritanceMarkersSupport

internal fun createEmmyLuaLspCustomization(project: Project): LspCustomization {
    return object : EmmyLuaLspCustomization(project) {
        override val inheritanceMarkersCustomizer = object : LspInheritanceMarkersSupport() {
            override fun shouldAskServerForMarkers(file: VirtualFile): Boolean {
                return LuaAnalysisEngineMode.isLspActive(project) &&
                    LuaAnalysisEngineMode.isLuaVirtualFile(file)
            }
        }
    }
}

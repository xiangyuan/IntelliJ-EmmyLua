package com.tang.intellij.lua.lsp

import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.platform.lsp.api.LspClient
import com.intellij.platform.lsp.api.LspIntegrationProvider
import com.intellij.platform.lsp.api.lsWidget.LspClientWidgetItem
import com.tang.intellij.lua.lang.LuaIcons

class EmmyLuaLspIntegrationProvider : LspIntegrationProvider {
    override fun fileOpened(
        project: Project,
        file: VirtualFile,
        clientStarter: LspIntegrationProvider.LspClientStarter
    ) {
        if (!LuaAnalysisEngineMode.isLspActive(project)) {
            return
        }
        if (!LuaAnalysisEngineMode.isLuaVirtualFile(file)) {
            return
        }
        clientStarter.ensureClientStarted(EmmyLuaLspClientDescriptor(project))
    }

    override fun createWidgetItem(
        lspClient: LspClient,
        currentFile: VirtualFile?
    ): LspClientWidgetItem {
        return LspClientWidgetItem(
            lspClient,
            currentFile,
            LuaIcons.FILE,
            LuaLspSettingsConfigurable::class.java
        )
    }
}

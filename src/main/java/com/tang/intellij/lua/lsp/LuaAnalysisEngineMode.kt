package com.tang.intellij.lua.lsp

import com.intellij.codeInsight.daemon.DaemonCodeAnalyzer
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.project.ProjectManager
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.psi.PsiElement
import com.intellij.util.FileContentUtil
import com.tang.intellij.lua.lang.LuaFileType

/**
 * Single source of truth controlling dual-mode switching between the Rust LSP engine
 * and the legacy Kotlin/PSI semantic engine.
 */
object LuaAnalysisEngineMode {
    @JvmStatic
    fun isNativeLspSupported(): Boolean {
        return LuaLspLifecycleBridge.instance.isNativeLspAvailable()
    }

    @JvmStatic
    fun isLspActive(project: Project?): Boolean {
        if (project == null || project.isDisposed || project.isDefault) {
            return false
        }
        val settings = LuaLspSettings.instance
        if (settings.engineMode != LuaEngineMode.RUST_LSP) {
            return false
        }
        if (!isNativeLspSupported()) {
            return false
        }
        return LuaLspBinaryLocator.findServerBinary() != null
    }

    @JvmStatic
    fun isLspActive(element: PsiElement?): Boolean {
        if (element == null || !element.isValid) return false
        return isLspActive(element.project)
    }

    @JvmStatic
    fun isLuaVirtualFile(file: VirtualFile?): Boolean {
        if (file == null || file.isDirectory) return false
        if (file.fileType == LuaFileType.INSTANCE) return true
        val lower = file.name.lowercase()
        return lower.endsWith(".lua") || lower.endsWith(".lua.txt")
    }

    @JvmStatic
    fun applyEngineModeChange() {
        val bridge = LuaLspLifecycleBridge.instance
        val settings = LuaLspSettings.instance
        val openProjects = ProjectManager.getInstance().openProjects
        for (project in openProjects) {
            if (project.isDisposed) continue
            if (settings.engineMode == LuaEngineMode.RUST_LSP && isLspActive(project)) {
                bridge.restart(project)
            } else {
                bridge.stop(project)
            }
            DaemonCodeAnalyzer.getInstance(project).restart()
        }
        ApplicationManager.getApplication().invokeLater {
            FileContentUtil.reparseOpenedFiles()
        }
    }
}

package com.tang.intellij.lua.lsp

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.VirtualFile

data class LspTargetLocation(
    val file: VirtualFile,
    val zeroBasedLine: Int,
    val zeroBasedCharacter: Int = 0
)

data class LspReferenceLocation(
    val file: VirtualFile,
    val startLine: Int,
    val startCharacter: Int,
    val endLine: Int,
    val endCharacter: Int
)

/**
 * Decouples the core plugin from IntelliJ Platform 2026.2+ `com.intellij.modules.lsp` classes
 * so the plugin cleanly degrades to the legacy PSI engine on older/non-LSP builds.
 */
interface LuaLspLifecycleBridge {
    fun isNativeLspAvailable(): Boolean
    fun isRunning(project: Project): Boolean
    fun startIfNeeded(project: Project)
    fun restart(project: Project)
    fun stop(project: Project)
    fun resolveDefinitionViaLsp(
        project: Project,
        file: VirtualFile,
        zeroBasedLine: Int,
        zeroBasedCharacter: Int
    ): List<LspTargetLocation> = emptyList()

    fun resolveTypeDefinitionViaLsp(
        project: Project,
        file: VirtualFile,
        zeroBasedLine: Int,
        zeroBasedCharacter: Int
    ): List<LspTargetLocation> = emptyList()

    fun resolveHoverViaLsp(
        project: Project,
        file: VirtualFile,
        zeroBasedLine: Int,
        zeroBasedCharacter: Int
    ): String? = null

    fun resolveWorkspaceSymbolViaLsp(
        project: Project,
        query: String
    ): List<LspTargetLocation> = emptyList()

    fun findReferencesViaLsp(
        project: Project,
        file: VirtualFile,
        zeroBasedLine: Int,
        zeroBasedCharacter: Int,
        includeDeclaration: Boolean = false
    ): List<LspReferenceLocation> = emptyList()

    companion object {
        private val fallback = LegacyFallbackLspBridge()

        val instance: LuaLspLifecycleBridge
            get() = ApplicationManager.getApplication().getService(LuaLspLifecycleBridge::class.java)
                ?: fallback
    }
}

open class LegacyFallbackLspBridge : LuaLspLifecycleBridge {
    override fun isNativeLspAvailable(): Boolean = false
    override fun isRunning(project: Project): Boolean = false
    override fun startIfNeeded(project: Project) = Unit
    override fun restart(project: Project) = Unit
    override fun stop(project: Project) = Unit
}

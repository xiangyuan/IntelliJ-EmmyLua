package com.tang.intellij.lua.lsp

import com.intellij.execution.ExecutionException
import com.intellij.execution.configurations.GeneralCommandLine
import com.intellij.openapi.project.BaseProjectDirectories.Companion.getBaseDirectories
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.platform.lsp.api.LspClientDescriptor
import com.intellij.platform.lsp.api.customization.LspCustomization
import org.eclipse.lsp4j.ConfigurationItem
import java.nio.charset.StandardCharsets

/**
 * Explicitly scopes `emmy_luals` workspace roots to `project.basePath` rather than relying on
 * `ProjectWideLspClientDescriptor` (`BaseProjectDirectories.getBaseDirectories(project)`).
 *
 * Why: In JetBrains Rider C# Unity `.sln` projects, `BaseProjectDirectories` can include an
 * enclosing parent folder (e.g. `/Users/<user>/Develop` instead of `/Users/<user>/Develop/gio`),
 * causing `emmy_luals` to index tens of thousands of unrelated Lua files across sibling repos!
 */
class EmmyLuaLspClientDescriptor(project: Project) :
    LspClientDescriptor(project, "EmmyLua Rust LS", *resolveScopedWorkspaceRoots(project)) {

    override fun isSupportedFile(file: VirtualFile): Boolean {
        return LuaAnalysisEngineMode.isLspActive(project) &&
            LuaAnalysisEngineMode.isLuaVirtualFile(file)
    }

    override fun getLanguageId(file: VirtualFile): String {
        // Ensure both `.lua` and Unity `.lua.txt` are treated as Lua by emmy_luals
        return "lua"
    }

    @Throws(ExecutionException::class)
    override fun createCommandLine(): GeneralCommandLine {
        val binary = LuaLspBinaryLocator.findServerBinary()
            ?: throw ExecutionException(
                "emmy_luals binary not found. Please build native/luals or configure the path in Settings -> EmmyLua -> Rust Language Server."
            )

        val settings = LuaLspSettings.instance
        val cmd = GeneralCommandLine(
            binary.toString(),
            "--editor", "intellij",
            "--log-level", settings.logLevel.ifBlank { "info" }
        ).withCharset(StandardCharsets.UTF_8)

        project.basePath?.let { basePath ->
            cmd.withWorkDirectory(basePath)
        }
        LuaLspStatusBarWidgetFactory.scheduleRefresh(project)
        return cmd
    }

    override fun getWorkspaceConfiguration(item: ConfigurationItem): Any? {
        val syncService = LuaWorkspaceSyncService.getInstance(project)
        val detection = syncService.latestDetection ?: syncService.detectWorkspaceBlocking()
        return LuaEmmyrcConfigBuilder.buildWorkspaceConfiguration(
            projectBasePath = project.basePath,
            detection = detection,
            section = item.section
        )
    }

    override val lspCustomization: LspCustomization = createEmmyLuaLspCustomization(project)

    companion object {
        private fun resolveScopedWorkspaceRoots(project: Project): Array<VirtualFile> {
            val basePath = project.basePath
            if (!basePath.isNullOrBlank()) {
                val baseVf = LocalFileSystem.getInstance().findFileByPath(basePath.replace('\\', '/'))
                if (baseVf != null && baseVf.isDirectory) {
                    return arrayOf(baseVf)
                }
            }
            return project.getBaseDirectories().toTypedArray()
        }
    }
}

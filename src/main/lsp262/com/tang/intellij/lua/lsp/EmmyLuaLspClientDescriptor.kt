package com.tang.intellij.lua.lsp

import com.intellij.execution.ExecutionException
import com.intellij.execution.configurations.GeneralCommandLine
import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.platform.lsp.api.ProjectWideLspClientDescriptor
import com.intellij.platform.lsp.api.customization.LspCustomization
import org.eclipse.lsp4j.ConfigurationItem
import java.nio.charset.StandardCharsets

class EmmyLuaLspClientDescriptor(project: Project) :
    ProjectWideLspClientDescriptor(project, "EmmyLua Rust LS") {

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
}

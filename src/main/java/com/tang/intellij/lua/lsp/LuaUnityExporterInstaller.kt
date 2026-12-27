package com.tang.intellij.lua.lsp

import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.LocalFileSystem
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.Paths

object LuaUnityExporterInstaller {
    private const val RESOURCE_PATH = "/unity/LuaApiExporter.cs"

    data class InstallResult(
        val success: Boolean,
        val targetPath: Path?,
        val message: String
    )

    fun installToUnityProject(project: Project): InstallResult {
        val basePath = project.basePath
            ?: return InstallResult(false, null, "Project has no base directory.")
        val unityRoot = findEnclosingUnityRoot(Paths.get(basePath))
            ?: return InstallResult(
                false,
                null,
                "Could not find Assets/ + ProjectSettings/ under $basePath or its parent directories."
            )
        val assetsDir = unityRoot.resolve("Assets")

        val stream = LuaUnityExporterInstaller::class.java.getResourceAsStream(RESOURCE_PATH)
            ?: return InstallResult(
                false,
                null,
                "Bundled resource $RESOURCE_PATH not found inside plugin jar."
            )

        val content = stream.use { it.readBytes().toString(StandardCharsets.UTF_8) }
        val targetDir = assetsDir.resolve("Editor").resolve("EmmyLua")
        Files.createDirectories(targetDir)
        val targetFile = targetDir.resolve("LuaApiExporter.cs")
        Files.write(targetFile, content.toByteArray(StandardCharsets.UTF_8))

        LocalFileSystem.getInstance().refreshAndFindFileByNioFile(targetFile)?.refresh(false, false)

        return InstallResult(
            success = true,
            targetPath = targetFile,
            message = "Installed LuaApiExporter.cs to $targetFile. " +
                "In Unity Editor, run Tools -> EmmyLua -> Export xLua C# API to populate .emmy/unity-api/."
        )
    }

    fun findEnclosingUnityRoot(startDir: Path): Path? {
        var cur: Path? = startDir.toAbsolutePath().normalize()
        for (depth in 0..4) {
            val dir = cur ?: break
            if (Files.isDirectory(dir.resolve("Assets")) && Files.isDirectory(dir.resolve("ProjectSettings"))) {
                return dir
            }
            cur = dir.parent
        }
        return null
    }
}

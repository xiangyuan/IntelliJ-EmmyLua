package com.tang.intellij.lua.lsp

import com.intellij.ide.plugins.PluginManagerCore
import com.intellij.openapi.extensions.PluginId
import com.intellij.openapi.util.SystemInfo
import com.intellij.util.system.CpuArch
import java.io.File
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.Paths

object LuaLspBinaryLocator {
    private const val PLUGIN_ID = "com.tang"

    data class BinaryResolution(
        val path: Path,
        val source: String
    )

    fun resolveServerBinary(): BinaryResolution? {
        // 1. User-configured explicit binary path
        val custom = LuaLspSettings.instance.customServerPath.trim()
        if (custom.isNotEmpty()) {
            val customPath = Paths.get(custom)
            if (Files.isRegularFile(customPath)) {
                ensureExecutable(customPath)
                return BinaryResolution(customPath, "custom")
            }
        }

        val exeName = if (SystemInfo.isWindows) "emmy_luals.exe" else "emmy_luals"
        val platformRel = platformRelativeDir()

        // 2. Bundled inside plugin installation directory: <plugin>/luals/<os>/<arch>/emmy_luals
        val pluginPath = PluginManagerCore.getPlugin(PluginId.getId(PLUGIN_ID))?.pluginPath
        if (pluginPath != null) {
            val candidates = listOf(
                pluginPath.resolve("luals").resolve(platformRel).resolve(exeName),
                pluginPath.resolve("lib").resolve("luals").resolve(platformRel).resolve(exeName)
            )
            for (candidate in candidates) {
                if (Files.isRegularFile(candidate)) {
                    ensureExecutable(candidate)
                    return BinaryResolution(candidate, "bundled")
                }
            }
        }

        // 3. Fallback lookup on PATH (emmy_luals first, then standard emmylua_ls)
        val fallbackNames = if (SystemInfo.isWindows) {
            listOf("emmy_luals.exe", "emmylua_ls.exe")
        } else {
            listOf("emmy_luals", "emmylua_ls")
        }
        val pathEnv = System.getenv("PATH").orEmpty()
        for (dir in pathEnv.split(File.pathSeparatorChar)) {
            if (dir.isBlank()) continue
            for (name in fallbackNames) {
                val candidate = Paths.get(dir, name)
                if (Files.isRegularFile(candidate)) {
                    ensureExecutable(candidate)
                    return BinaryResolution(candidate, "PATH")
                }
            }
        }

        // 4. Common cargo bin directory (~/.cargo/bin)
        val userHome = System.getProperty("user.home")
        if (!userHome.isNullOrBlank()) {
            val cargoBin = Paths.get(userHome, ".cargo", "bin")
            for (name in fallbackNames) {
                val candidate = cargoBin.resolve(name)
                if (Files.isRegularFile(candidate)) {
                    ensureExecutable(candidate)
                    return BinaryResolution(candidate, "cargo")
                }
            }
        }

        return null
    }

    fun findServerBinary(): Path? = resolveServerBinary()?.path

    fun supportsExtensionSubcommands(binary: Path): Boolean {
        val name = binary.fileName?.toString()?.lowercase().orEmpty()
        return name.startsWith("emmy_luals")
    }

    fun platformRelativeDir(): String {
        val osDir = when {
            SystemInfo.isMac -> "mac"
            SystemInfo.isWindows -> "windows"
            else -> "linux"
        }
        val archDir = if (CpuArch.isArm64()) "arm64" else "x64"
        return "$osDir/$archDir"
    }

    private fun ensureExecutable(path: Path) {
        if (!SystemInfo.isWindows) {
            try {
                val file = path.toFile()
                if (!file.canExecute()) {
                    file.setExecutable(true, false)
                }
            } catch (_: Throwable) {
                // Ignore permission errors on read-only mounts
            }
        }
    }
}

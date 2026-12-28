package com.tang.intellij.lua.lsp

import com.tang.intellij.lua.lang.LuaLanguageLevel
import com.tang.intellij.lua.project.LuaSettings
import java.nio.file.Files
import java.nio.file.Paths

/**
 * Constructs dynamic `workspace/configuration` ("emmylua") payloads for `emmy_luals`.
 *
 * Important: `emmylua_code_analysis::load_configs_raw` merges client config on top of
 * `.emmyrc.json` / `.luarc.json` (arrays are unioned; scalar fields from client config win).
 * Therefore, when a workspace already has `.emmyrc.json` or `.luarc.json`, we only contribute
 * non-intrusive library mounts (`.emmy/generated`, `.emmy/unity-api`) and Unity `.lua.txt`
 * extension support so explicit project configuration always takes precedence.
 */
object LuaEmmyrcConfigBuilder {

    fun buildWorkspaceConfiguration(
        projectBasePath: String?,
        detection: WorkspaceDetectionSnapshot?,
        section: String?
    ): Map<String, Any>? {
        if (section != null && section != "emmylua" && section != "Lua") {
            return null
        }

        val lspSettings = LuaLspSettings.instance
        val legacySettings = LuaSettings.instance
        val hasUserConfigFile = hasExplicitProjectConfig(projectBasePath)

        val libraries = linkedSetOf<String>()
        if (projectBasePath != null) {
            val base = Paths.get(projectBasePath)
            val generatedDir = base.resolve(".emmy").resolve("generated")
            if (Files.isDirectory(generatedDir) || lspSettings.enableOopSynthesis || lspSettings.autoSyncUnityMetadata) {
                libraries.add(".emmy/generated")
            }
            val unityApiDir = base.resolve(".emmy").resolve("unity-api")
            if (Files.isDirectory(unityApiDir) || detection?.isUnityProject == true) {
                libraries.add(".emmy/unity-api")
            }
        }
        for (root in legacySettings.additionalSourcesRoot) {
            if (root.isNotBlank()) {
                libraries.add(root.trim())
            }
        }

        val workspaceIsUnityRoot = detection?.isUnityProject == true &&
            (detection.unityRoot == null || detection.unityRoot == projectBasePath)

        val extensions = linkedSetOf(".lua")
        if (workspaceIsUnityRoot || (detection?.luaTxtFileCount ?: 0) > 0) {
            extensions.add(".lua.txt")
        }

        // Non-clobbering mode when user already maintains .emmyrc.json / .luarc.json
        if (hasUserConfigFile) {
            val result = linkedMapOf<String, Any>()
            if (libraries.isNotEmpty()) {
                result["workspace"] = mapOf("library" to libraries.toList())
            }
            if (extensions.contains(".lua.txt")) {
                result["runtime"] = mapOf("extensions" to extensions.toList())
            }
            return result.ifEmpty { null }
        }

        // Zero-config mode: assemble full intelligent defaults from detection + IDE settings
        val luaVersion = mapLuaVersion(legacySettings.languageLevel, detection)
        val requirePatterns = linkedSetOf("?.lua", "?/init.lua")
        if (extensions.contains(".lua.txt")) {
            requirePatterns.add("?.lua.txt")
            requirePatterns.add("?/init.lua.txt")
        }
        detection?.requirePatterns?.forEach { requirePatterns.add(it) }

        val requireLike = linkedSetOf<String>()
        legacySettings.requireLikeFunctionNames
            .filter { it.isNotBlank() && it != "require" }
            .forEach { requireLike.add(it.trim()) }
        detection?.requireLikeFunctions?.forEach { requireLike.add(it) }

        val ignoreDirs = linkedSetOf(
            ".git", ".idea", ".vscode", ".agents", ".aibridge", ".claude", ".codex", ".local",
            "node_modules"
        )
        if (workspaceIsUnityRoot) {
            ignoreDirs.addAll(
                listOf(
                    "Library", "Temp", "Logs", "obj", "Obj", "Build", "Builds",
                    "Bundles", "Bundles_Build", "SDKCache", "Packages", "UserSettings",
                    "StreamingAssets", "xcode", "XfogLogs"
                )
            )
        }

        val globals = linkedSetOf<String>()
        if (detection?.isUnityProject == true || detection?.hasXlua == true) {
            globals.addAll(listOf("CS", "typeof", "xlua"))
        }

        val runtimeMap = linkedMapOf<String, Any>(
            "version" to luaVersion,
            "extensions" to extensions.toList(),
            "requirePattern" to requirePatterns.toList()
        )
        if (requireLike.isNotEmpty()) {
            runtimeMap["requireLikeFunction"] = requireLike.toList()
        }

        val workspaceMap = linkedMapOf<String, Any>(
            "ignoreDir" to ignoreDirs.toList(),
            "library" to libraries.toList()
        )

        val autoRequireFn = detection?.preferredAutoRequireFunction
            ?.takeIf { it.isNotBlank() }
            ?: "require"
        val completionMap = mapOf(
            "enable" to true,
            "autoRequire" to lspSettings.enableAutoRequire,
            "autoRequireFunction" to autoRequireFn,
            "autoRequireSeparator" to "."
        )

        val hintMap = mapOf(
            "enable" to lspSettings.enableInlayHints,
            "paramHint" to lspSettings.enableParamHints,
            "localHint" to lspSettings.enableLocalTypeHints,
            "indexHint" to lspSettings.enableInlayHints,
            "overrideHint" to lspSettings.enableOverrideHints
        )

        val diagnosticsMap = linkedMapOf<String, Any>(
            "enable" to lspSettings.enableDiagnostics
        )
        if (globals.isNotEmpty()) {
            diagnosticsMap["globals"] = globals.toList()
        }

        return linkedMapOf(
            "runtime" to runtimeMap,
            "workspace" to workspaceMap,
            "completion" to completionMap,
            "hint" to hintMap,
            "diagnostics" to diagnosticsMap
        )
    }

    fun hasExplicitProjectConfig(projectBasePath: String?): Boolean {
        if (projectBasePath.isNullOrBlank()) return false
        val root = Paths.get(projectBasePath)
        return Files.isRegularFile(root.resolve(".emmyrc.json")) ||
            Files.isRegularFile(root.resolve(".emmyrc.lua")) ||
            Files.isRegularFile(root.resolve(".luarc.json"))
    }

    private fun mapLuaVersion(
        level: LuaLanguageLevel,
        detection: WorkspaceDetectionSnapshot?
    ): String {
        if (detection?.hasXlua == true || detection?.isUnityProject == true) {
            return detection.suggestedLuaVersion.ifBlank { "Lua5.4" }
        }
        return when (level) {
            LuaLanguageLevel.LUA50 -> "Lua5.1"
            LuaLanguageLevel.LUA51 -> "Lua5.1"
            LuaLanguageLevel.LUA52 -> "Lua5.2"
            LuaLanguageLevel.LUA53 -> "Lua5.3"
            LuaLanguageLevel.LUA54 -> "Lua5.4"
        }
    }
}

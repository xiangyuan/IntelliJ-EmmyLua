package com.tang.intellij.lua.lsp

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.components.PersistentStateComponent
import com.intellij.openapi.components.State
import com.intellij.openapi.components.Storage
import com.intellij.util.xmlb.XmlSerializerUtil

enum class LuaEngineMode {
    RUST_LSP,
    LEGACY_PSI
}

@State(name = "LuaLspSettings", storages = [Storage("emmy_lsp.xml")])
class LuaLspSettings : PersistentStateComponent<LuaLspSettings> {
    var engineMode: LuaEngineMode = LuaEngineMode.RUST_LSP
    var customServerPath: String = ""
    var logLevel: String = "info"

    // Core modern IDE features backed by Rust LS
    var enableAutoRequire: Boolean = true
    var enableInlayHints: Boolean = true
    var enableLocalTypeHints: Boolean = true
    var enableParamHints: Boolean = true
    var enableOverrideHints: Boolean = true
    var enableDiagnostics: Boolean = true
    var enableRustFormatting: Boolean = true

    // Zero-annotation OOP & Unity/xLua extensions
    var enableOopSynthesis: Boolean = true
    var oopFactoryNames: String = "class;Class;BaseClass;DefineClass;middleclass;CreateClass"
    var autoSyncUnityMetadata: Boolean = true

    override fun getState(): LuaLspSettings = this

    override fun loadState(state: LuaLspSettings) {
        XmlSerializerUtil.copyBean(state, this)
    }

    fun oopFactoryList(): List<String> {
        return oopFactoryNames
            .split(';', ',')
            .map { it.trim() }
            .filter { it.isNotEmpty() }
    }

    companion object {
        val instance: LuaLspSettings
            get() = ApplicationManager.getApplication().getService(LuaLspSettings::class.java)
    }
}

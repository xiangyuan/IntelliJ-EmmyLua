package com.tang.intellij.lua.lsp

import com.intellij.openapi.fileChooser.FileChooserDescriptorFactory
import com.intellij.openapi.options.SearchableConfigurable
import com.intellij.openapi.project.ProjectManager
import com.intellij.openapi.ui.ComboBox
import com.intellij.openapi.ui.TextFieldWithBrowseButton
import com.intellij.ui.components.JBCheckBox
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBTextField
import com.intellij.util.ui.FormBuilder
import java.awt.FlowLayout
import javax.swing.JButton
import javax.swing.JComponent
import javax.swing.JPanel

class LuaLspSettingsConfigurable : SearchableConfigurable {
    private val settings = LuaLspSettings.instance

    private val engineModeCombo = ComboBox(LuaEngineMode.values())
    private val serverPathField = TextFieldWithBrowseButton()
    private val statusLabel = JBLabel()
    private val logLevelCombo = ComboBox(arrayOf("error", "warn", "info", "debug"))

    private val autoRequireCheck = JBCheckBox("Enable Auto-Require completion (auto insert local M = require(...))")
    private val inlayHintsCheck = JBCheckBox("Enable Inlay Hints (inferred types, parameter names, overrides)")
    private val localHintsCheck = JBCheckBox("Show inferred local variable type hints")
    private val paramHintsCheck = JBCheckBox("Show function argument name hints")
    private val overrideHintsCheck = JBCheckBox("Show method override hints")
    private val diagnosticsCheck = JBCheckBox("Enable Rust static diagnostics (50+ type & flow rules)")
    private val rustFormattingCheck = JBCheckBox("Use Rust formatter (emmylua_formatter) via LSP")

    private val oopSynthCheck = JBCheckBox("Offline static Lua inference (cross-file OOP, call-site & duck-typing params, string rules)")
    private val oopFactoriesField = JBTextField()
    private val unitySyncCheck = JBCheckBox("Offline external truth sources (.NET DLL / C# jump, Unity .prefab UI, .proto, config tables, snapshots)")

    private var rootPanel: JPanel? = null

    override fun getId(): String = "preferences.Lua.Lsp"

    override fun getDisplayName(): String = "Rust Language Server"

    override fun createComponent(): JComponent {
        serverPathField.addBrowseFolderListener(
            null,
            FileChooserDescriptorFactory.createSingleFileNoJarsDescriptor()
                .withTitle("Select emmy_luals or emmylua_ls Executable")
        )

        val actionsRow = JPanel(FlowLayout(FlowLayout.LEFT, 8, 0)).apply {
            val restartBtn = JButton("Restart Language Server").apply {
                addActionListener {
                    for (p in ProjectManager.getInstance().openProjects) {
                        if (!p.isDisposed) {
                            LuaLspLifecycleBridge.instance.restart(p)
                        }
                    }
                    refreshStatusLabel()
                }
            }
            val syncBtn = JButton("Sync OOP & Unity Metadata Now").apply {
                addActionListener {
                    for (p in ProjectManager.getInstance().openProjects) {
                        if (!p.isDisposed) {
                            LuaWorkspaceSyncService.getInstance(p).syncMetadataAsync(notifyUser = true)
                        }
                    }
                }
            }
            add(restartBtn)
            add(syncBtn)
        }

        val panel = FormBuilder.createFormBuilder()
            .addLabeledComponent("Analysis Engine Mode:", engineModeCombo)
            .addLabeledComponent("Engine Status:", statusLabel)
            .addLabeledComponent("Custom emmy_luals Path (optional):", serverPathField)
            .addLabeledComponent("Server Log Level:", logLevelCombo)
            .addComponent(actionsRow)
            .addSeparator(8)
            .addComponent(autoRequireCheck)
            .addComponent(inlayHintsCheck)
            .addComponent(localHintsCheck)
            .addComponent(paramHintsCheck)
            .addComponent(overrideHintsCheck)
            .addComponent(diagnosticsCheck)
            .addComponent(rustFormattingCheck)
            .addSeparator(8)
            .addComponent(oopSynthCheck)
            .addLabeledComponent("OOP Factory Function Names (; separated):", oopFactoriesField)
            .addComponent(unitySyncCheck)
            .addComponentFillVertically(JPanel(), 0)
            .panel

        reset()
        rootPanel = panel
        return panel
    }

    private fun refreshStatusLabel() {
        val nativeOk = LuaAnalysisEngineMode.isNativeLspSupported()
        val resolution = LuaLspBinaryLocator.resolveServerBinary()
        statusLabel.text = when {
            !nativeOk -> "Native LSP API unavailable on this IDE build (using Legacy PSI engine)."
            resolution == null -> "Binary not found (will fall back to Legacy PSI until emmy_luals is installed)."
            else -> "Ready (${resolution.source}): ${resolution.path}"
        }
    }

    override fun isModified(): Boolean {
        return engineModeCombo.selectedItem != settings.engineMode ||
            serverPathField.text.trim() != settings.customServerPath ||
            logLevelCombo.selectedItem != settings.logLevel ||
            autoRequireCheck.isSelected != settings.enableAutoRequire ||
            inlayHintsCheck.isSelected != settings.enableInlayHints ||
            localHintsCheck.isSelected != settings.enableLocalTypeHints ||
            paramHintsCheck.isSelected != settings.enableParamHints ||
            overrideHintsCheck.isSelected != settings.enableOverrideHints ||
            diagnosticsCheck.isSelected != settings.enableDiagnostics ||
            rustFormattingCheck.isSelected != settings.enableRustFormatting ||
            oopSynthCheck.isSelected != settings.enableOopSynthesis ||
            oopFactoriesField.text.trim() != settings.oopFactoryNames ||
            unitySyncCheck.isSelected != settings.autoSyncUnityMetadata
    }

    override fun apply() {
        settings.engineMode = (engineModeCombo.selectedItem as? LuaEngineMode) ?: LuaEngineMode.RUST_LSP
        settings.customServerPath = serverPathField.text.trim()
        settings.logLevel = (logLevelCombo.selectedItem as? String) ?: "info"
        settings.enableAutoRequire = autoRequireCheck.isSelected
        settings.enableInlayHints = inlayHintsCheck.isSelected
        settings.enableLocalTypeHints = localHintsCheck.isSelected
        settings.enableParamHints = paramHintsCheck.isSelected
        settings.enableOverrideHints = overrideHintsCheck.isSelected
        settings.enableDiagnostics = diagnosticsCheck.isSelected
        settings.enableRustFormatting = rustFormattingCheck.isSelected
        settings.enableOopSynthesis = oopSynthCheck.isSelected
        settings.oopFactoryNames = oopFactoriesField.text.trim()
        settings.autoSyncUnityMetadata = unitySyncCheck.isSelected

        refreshStatusLabel()
        LuaAnalysisEngineMode.applyEngineModeChange()
    }

    override fun reset() {
        engineModeCombo.selectedItem = settings.engineMode
        serverPathField.text = settings.customServerPath
        logLevelCombo.selectedItem = settings.logLevel
        autoRequireCheck.isSelected = settings.enableAutoRequire
        inlayHintsCheck.isSelected = settings.enableInlayHints
        localHintsCheck.isSelected = settings.enableLocalTypeHints
        paramHintsCheck.isSelected = settings.enableParamHints
        overrideHintsCheck.isSelected = settings.enableOverrideHints
        diagnosticsCheck.isSelected = settings.enableDiagnostics
        rustFormattingCheck.isSelected = settings.enableRustFormatting
        oopSynthCheck.isSelected = settings.enableOopSynthesis
        oopFactoriesField.text = settings.oopFactoryNames
        unitySyncCheck.isSelected = settings.autoSyncUnityMetadata
        refreshStatusLabel()
    }
}

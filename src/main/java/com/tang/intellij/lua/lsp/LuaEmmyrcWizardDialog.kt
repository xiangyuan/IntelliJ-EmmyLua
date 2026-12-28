package com.tang.intellij.lua.lsp

import com.google.gson.GsonBuilder
import com.google.gson.JsonArray
import com.google.gson.JsonObject
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.ComboBox
import com.intellij.openapi.ui.DialogWrapper
import com.intellij.openapi.util.SystemInfo
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.ui.components.JBCheckBox
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBScrollPane
import com.intellij.ui.components.JBTextArea
import com.intellij.ui.components.JBTextField
import com.intellij.util.ui.FormBuilder
import java.awt.Dimension
import java.awt.Font
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Paths
import javax.swing.JButton
import javax.swing.JComponent
import javax.swing.JPanel
import javax.swing.event.DocumentEvent
import javax.swing.event.DocumentListener

class LuaEmmyrcWizardDialog(
    private val project: Project,
    private val detection: WorkspaceDetectionSnapshot
) : DialogWrapper(project) {
    private val gson = GsonBuilder().setPrettyPrinting().create()

    private val luaVersionCombo = ComboBox(
        arrayOf("Lua5.4", "Lua5.3", "Lua5.1", "LuaJIT", "Lua5.2", "Lua5.5", "LuaLatest")
    )
    private val luaTxtCheck = JBCheckBox("Include Unity .lua.txt extension")
    private val unityModeCheck = JBCheckBox("Enable Unity + xLua globals (CS, typeof, xlua) & Unity API libraries")
    private val sourceRootsField = JBTextField()
    private val requireLikeField = JBTextField()
    private val oopFactoriesField = JBTextField()
    private val autoRequireCheck = JBCheckBox("Enable Auto-Require completion")
    private val inlayHintsCheck = JBCheckBox("Enable Inlay Type & Parameter Hints")
    private val diagnosticsCheck = JBCheckBox("Enable Rust Static Diagnostics")
    private val writeRulesJsonCheck = JBCheckBox("Generate / update .emmy/rules.json from detected framework calls")
    private val suggestedRuleCheckboxes: List<Pair<SuggestedStringRuleSnapshot, JBCheckBox>> =
        detection.suggestedStringRules.map { rule ->
            val sampleText = if (rule.sampleKeys.isNotEmpty()) {
                " e.g. \"${rule.sampleKeys.take(3).joinToString("\", \"")}\""
            } else {
                ""
            }
            val tplText = rule.targetTemplates.take(3).joinToString(" | ")
            rule to JBCheckBox("${rule.call}(\"{Key}\") -> $tplText  [${rule.hitCount}x$sampleText]", true)
        }
    private val previewArea = JBTextArea().apply {
        isEditable = false
        font = Font(Font.MONOSPACED, Font.PLAIN, 12)
    }

    init {
        title = "EmmyLua Workspace Configuration (.emmyrc.json Wizard)"
        setOKButtonText("Write .emmyrc.json & Sync")

        luaVersionCombo.selectedItem = detection.suggestedLuaVersion.ifBlank { "Lua5.4" }
        val workspaceIsUnityRoot = detection.isUnityProject &&
            (detection.unityRoot == null || samePath(detection.unityRoot, project.basePath))
        luaTxtCheck.isSelected = workspaceIsUnityRoot || detection.luaTxtFileCount > 0
        unityModeCheck.isSelected = detection.isUnityProject || detection.hasXlua
        sourceRootsField.text = detection.luaSourceRoots.joinToString(", ")
        requireLikeField.text = detection.requireLikeFunctions.joinToString(", ")
        oopFactoriesField.text = if (detection.detectedOopFactories.isNotEmpty()) {
            detection.detectedOopFactories.joinToString(", ")
        } else {
            LuaLspSettings.instance.oopFactoryList().joinToString(", ")
        }
        autoRequireCheck.isSelected = LuaLspSettings.instance.enableAutoRequire
        inlayHintsCheck.isSelected = LuaLspSettings.instance.enableInlayHints
        diagnosticsCheck.isSelected = LuaLspSettings.instance.enableDiagnostics
        writeRulesJsonCheck.isSelected = !detection.hasRulesJson &&
            (detection.suggestedStringRules.isNotEmpty() || detection.suggestedEventCalls.isNotEmpty())

        init()
        wirePreviewListeners()
        refreshPreview()
    }

    override fun createCenterPanel(): JComponent {
        val summaryText = buildString {
            append("Detected: ")
            if (detection.isUnityProject) {
                append("Unity")
                detection.unityVersion?.let { append(" $it") }
                if (detection.hasXlua) append(" + xLua")
                if (!detection.unityRoot.isNullOrBlank() && !samePath(detection.unityRoot, project.basePath)) {
                    append(" [parent: ${detection.unityRoot}]")
                }
            } else {
                append("General Lua workspace")
            }
            append(" (${detection.luaFileCount} .lua, ${detection.luaTxtFileCount} .lua.txt)")
        }

        val refreshBtn = JButton("Refresh Preview").apply {
            addActionListener { refreshPreview() }
        }

        val previewScroll = JBScrollPane(previewArea).apply {
            preferredSize = Dimension(640, 260)
        }

        val builder = FormBuilder.createFormBuilder()
            .addComponent(JBLabel(summaryText))
            .addSeparator(6)
            .addLabeledComponent("Lua Runtime Version:", luaVersionCombo)
            .addComponent(luaTxtCheck)
            .addComponent(unityModeCheck)
            .addLabeledComponent("Lua Source Roots (, separated):", sourceRootsField)
            .addLabeledComponent("Custom require-like Functions (, separated):", requireLikeField)
            .addLabeledComponent("Zero-Annotation OOP Factories (, separated):", oopFactoriesField)
            .addComponent(autoRequireCheck)
            .addComponent(inlayHintsCheck)
            .addComponent(diagnosticsCheck)

        if (suggestedRuleCheckboxes.isNotEmpty() || detection.suggestedEventCalls.isNotEmpty()) {
            builder.addSeparator(6)
            builder.addComponent(writeRulesJsonCheck)
            for ((_, cb) in suggestedRuleCheckboxes.take(6)) {
                builder.addComponent(cb)
            }
            if (detection.suggestedEventCalls.isNotEmpty()) {
                builder.addComponent(
                    JBLabel("Detected Event calls: ${detection.suggestedEventCalls.take(6).joinToString(", ")}")
                )
            }
        }

        return builder
            .addComponent(refreshBtn)
            .addLabeledComponent("Generated .emmyrc.json Preview:", previewScroll, 4, true)
            .panel
    }

    private fun wirePreviewListeners() {
        val update = { refreshPreview() }
        luaVersionCombo.addActionListener { update() }
        luaTxtCheck.addActionListener { update() }
        unityModeCheck.addActionListener { update() }
        autoRequireCheck.addActionListener { update() }
        inlayHintsCheck.addActionListener { update() }
        diagnosticsCheck.addActionListener { update() }

        val docListener = object : DocumentListener {
            override fun insertUpdate(e: DocumentEvent?) = update()
            override fun removeUpdate(e: DocumentEvent?) = update()
            override fun changedUpdate(e: DocumentEvent?) = update()
        }
        sourceRootsField.document.addDocumentListener(docListener)
        requireLikeField.document.addDocumentListener(docListener)
        oopFactoriesField.document.addDocumentListener(docListener)
    }

    fun buildEmmyrcJson(): String {
        val extensions = mutableListOf(".lua")
        if (luaTxtCheck.isSelected) {
            extensions.add(".lua.txt")
        }

        val roots = parseCsv(sourceRootsField.text)
        val requirePatterns = linkedSetOf("?.lua", "?/init.lua")
        if (luaTxtCheck.isSelected) {
            requirePatterns.add("?.lua.txt")
            requirePatterns.add("?/init.lua.txt")
        }
        for (root in roots) {
            if (root != ".") {
                requirePatterns.add("$root/?.lua")
                requirePatterns.add("$root/?/init.lua")
                if (luaTxtCheck.isSelected) {
                    requirePatterns.add("$root/?.lua.txt")
                    requirePatterns.add("$root/?/init.lua.txt")
                }
            }
        }

        val libraries = mutableListOf(".emmy/generated")
        if (unityModeCheck.isSelected) {
            libraries.add(".emmy/unity-api")
        }

        val ignoreDirs = mutableListOf(".git", ".idea")
        if (unityModeCheck.isSelected) {
            ignoreDirs.addAll(listOf("Library", "Temp", "Logs", "Obj", "Builds", "UserSettings"))
        }

        val globals = mutableListOf<String>()
        if (unityModeCheck.isSelected) {
            globals.addAll(listOf("CS", "typeof", "xlua"))
        }

        val root = linkedMapOf<String, Any>(
            "\$schema" to "https://raw.githubusercontent.com/EmmyLuaLs/emmylua-analyzer-rust/refs/heads/main/crates/emmylua_code_analysis/resources/schema.json",
            "runtime" to linkedMapOf(
                "version" to ((luaVersionCombo.selectedItem as? String) ?: "Lua5.4"),
                "extensions" to extensions,
                "requirePattern" to requirePatterns.toList(),
                "requireLikeFunction" to parseCsv(requireLikeField.text)
            ),
            "workspace" to linkedMapOf(
                "ignoreDir" to ignoreDirs,
                "library" to libraries
            ),
            "completion" to linkedMapOf(
                "enable" to true,
                "autoRequire" to autoRequireCheck.isSelected,
                "autoRequireFunction" to detection.preferredAutoRequireFunction.ifBlank { "require" },
                "autoRequireSeparator" to "."
            ),
            "diagnostics" to linkedMapOf(
                "enable" to diagnosticsCheck.isSelected,
                "globals" to globals
            ),
            "hint" to linkedMapOf(
                "enable" to inlayHintsCheck.isSelected,
                "paramHint" to inlayHintsCheck.isSelected,
                "localHint" to inlayHintsCheck.isSelected,
                "indexHint" to inlayHintsCheck.isSelected,
                "overrideHint" to inlayHintsCheck.isSelected
            )
        )
        return gson.toJson(root) + "\n"
    }

    private fun refreshPreview() {
        previewArea.text = buildEmmyrcJson()
        previewArea.caretPosition = 0
    }

    override fun doOKAction() {
        val basePath = project.basePath
        if (basePath != null) {
            val factories = parseCsv(oopFactoriesField.text)
            if (factories.isNotEmpty()) {
                LuaLspSettings.instance.oopFactoryNames = factories.joinToString(";")
            }

            val target = Paths.get(basePath, ".emmyrc.json")
            Files.write(target, buildEmmyrcJson().toByteArray(StandardCharsets.UTF_8))
            LocalFileSystem.getInstance().refreshAndFindFileByNioFile(target)?.refresh(false, false)

            if (writeRulesJsonCheck.isSelected) {
                writeOrMergeRulesJson(basePath)
            }

            LuaWorkspaceSyncService.getInstance(project).syncMetadataAsync(
                writeEmmyrcIfMissing = false,
                forceUnity = unityModeCheck.isSelected,
                restartLspOnChange = true,
                notifyUser = true
            ) {
                LuaLspLifecycleBridge.instance.restart(project)
            }
        }
        super.doOKAction()
    }

    private fun writeOrMergeRulesJson(basePath: String) {
        val selectedRules = suggestedRuleCheckboxes
            .filter { (_, cb) -> cb.isSelected }
            .map { (rule, _) -> rule }
        val eventCalls = detection.suggestedEventCalls
        if (selectedRules.isEmpty() && eventCalls.isEmpty()) return

        val emmyDir = Paths.get(basePath, ".emmy")
        Files.createDirectories(emmyDir)
        val rulesPath = emmyDir.resolve("rules.json")

        val root = if (Files.isRegularFile(rulesPath)) {
            try {
                gson.fromJson(Files.readString(rulesPath, StandardCharsets.UTF_8), JsonObject::class.java)
                    ?: JsonObject()
            } catch (_: Throwable) {
                JsonObject()
            }
        } else {
            JsonObject()
        }

        val rulesArr = root.getAsJsonArray("stringKeyRules") ?: JsonArray().also {
            root.add("stringKeyRules", it)
        }
        val existingCalls = HashSet<String>()
        for (el in rulesArr) {
            if (el.isJsonObject) {
                el.asJsonObject.get("call")?.asString?.let(existingCalls::add)
            }
        }
        for (rule in selectedRules) {
            if (rule.call.isBlank() || rule.call in existingCalls) continue
            val obj = JsonObject()
            obj.addProperty("call", rule.call)
            val tpls = JsonArray()
            for (tpl in rule.targetTemplates) tpls.add(tpl)
            obj.add("targetTemplates", tpls)
            obj.addProperty("argIndex", 0)
            rulesArr.add(obj)
            existingCalls.add(rule.call)
        }

        if (eventCalls.isNotEmpty()) {
            val eventObj = root.getAsJsonObject("eventRules") ?: JsonObject().also {
                root.add("eventRules", it)
            }
            val callsArr = eventObj.getAsJsonArray("calls") ?: JsonArray().also {
                eventObj.add("calls", it)
            }
            val existingEvents = HashSet<String>()
            for (el in callsArr) {
                if (el.isJsonPrimitive) existingEvents.add(el.asString)
            }
            for (ev in eventCalls) {
                if (ev.isNotBlank() && ev !in existingEvents) {
                    callsArr.add(ev)
                    existingEvents.add(ev)
                }
            }
        }

        Files.writeString(rulesPath, gson.toJson(root) + "\n", StandardCharsets.UTF_8)
        LocalFileSystem.getInstance().refreshAndFindFileByNioFile(rulesPath)?.refresh(false, false)
    }

    private fun parseCsv(raw: String): List<String> {
        return raw.split(',', ';').map { it.trim() }.filter { it.isNotEmpty() }
    }

    private fun samePath(a: String?, b: String?): Boolean {
        if (a.isNullOrBlank() || b.isNullOrBlank()) return false
        val na = a.replace('\\', '/').trimEnd('/')
        val nb = b.replace('\\', '/').trimEnd('/')
        return na.equals(nb, ignoreCase = SystemInfo.isWindows)
    }
}

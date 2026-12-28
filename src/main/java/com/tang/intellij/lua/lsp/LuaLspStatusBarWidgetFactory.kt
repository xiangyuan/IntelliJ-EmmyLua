package com.tang.intellij.lua.lsp

import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.options.ShowSettingsUtil
import com.intellij.openapi.progress.ProgressIndicator
import com.intellij.openapi.progress.ProgressManager
import com.intellij.openapi.progress.Task
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.popup.JBPopupFactory
import com.intellij.openapi.ui.popup.ListPopup
import com.intellij.openapi.ui.popup.PopupStep
import com.intellij.openapi.ui.popup.util.BaseListPopupStep
import com.intellij.openapi.wm.StatusBar
import com.intellij.openapi.wm.StatusBarWidget
import com.intellij.openapi.wm.StatusBarWidgetFactory
import com.tang.intellij.lua.lang.LuaIcons
import javax.swing.Icon

/**
 * Bottom status bar indicator (`EmmyLua LS`) providing real-time Rust Language Server status,
 * metadata sync summary (UI classes, C# globals, latency), and 1-click quick actions.
 */
class LuaLspStatusBarWidgetFactory : StatusBarWidgetFactory {

    override fun getId(): String = WIDGET_ID

    override fun getDisplayName(): String = "EmmyLua Rust Language Server"

    override fun isAvailable(project: Project): Boolean = !project.isDisposed

    override fun createWidget(project: Project): StatusBarWidget = LuaLspStatusBarWidget(project)

    override fun disposeWidget(widget: StatusBarWidget) {
        widget.dispose()
    }

    override fun canBeEnabledOn(statusBar: StatusBar): Boolean = true

    companion object {
        const val WIDGET_ID = "EmmyLua.LspStatusWidget"
    }
}

private data class StatusMenuItem(
    val id: String,
    val title: String,
    val selectable: Boolean = true
)

private class LuaLspStatusBarWidget(private val project: Project) :
    StatusBarWidget, StatusBarWidget.MultipleTextValuesPresentation {

    private var statusBar: StatusBar? = null

    override fun ID(): String = LuaLspStatusBarWidgetFactory.WIDGET_ID

    override fun getPresentation(): StatusBarWidget.WidgetPresentation = this

    override fun install(statusBar: StatusBar) {
        this.statusBar = statusBar
    }

    override fun dispose() {
        statusBar = null
    }

    override fun getIcon(): Icon = LuaIcons.FILE

    override fun getSelectedValue(): String {
        if (project.isDisposed) return "EmmyLua"
        if (!LuaAnalysisEngineMode.isLspActive(project)) {
            return "EmmyLua: Legacy PSI"
        }
        val syncService = LuaWorkspaceSyncService.getInstance(project)
        if (syncService.isSyncing) {
            return "EmmyLua LS: Syncing..."
        }
        val running = LuaLspLifecycleBridge.instance.isRunning(project)
        val res = syncService.latestSyncResult
        return when {
            !running -> "EmmyLua LS: Idle"
            res != null && res.success && res.boundPrefabClassesCount > 0 ->
                "EmmyLua LS · ${res.boundPrefabClassesCount} UI"
            res != null && res.success && res.oopClassesCount > 0 ->
                "EmmyLua LS · ${res.oopClassesCount} OOP"
            else -> "EmmyLua LS"
        }
    }

    override fun getTooltipText(): String {
        if (project.isDisposed) return "EmmyLua Rust Language Server"
        if (!LuaAnalysisEngineMode.isLspActive(project)) {
            return "EmmyLua is running in Legacy PSI mode. Click to configure."
        }
        val syncService = LuaWorkspaceSyncService.getInstance(project)
        val running = LuaLspLifecycleBridge.instance.isRunning(project)
        val state = if (syncService.isSyncing) "Syncing metadata..." else if (running) "Running" else "Idle"
        val details = syncService.latestSyncResult?.message ?: "Click for quick actions"
        return "EmmyLua Rust LS ($state)\n$details"
    }

    override fun getPopup(): ListPopup {
        val syncService = LuaWorkspaceSyncService.getInstance(project)
        val isLsp = LuaAnalysisEngineMode.isLspActive(project)
        val running = isLsp && LuaLspLifecycleBridge.instance.isRunning(project)
        val last = syncService.latestSyncResult

        val items = mutableListOf<StatusMenuItem>()
        val statusHeader = buildString {
            append(if (!isLsp) "Mode: Legacy PSI" else if (running) "Rust LS: Running" else "Rust LS: Idle")
            if (last != null && last.success) {
                if (last.elapsedMs >= 0) append(" (${last.elapsedMs}ms)")
                if (last.boundPrefabClassesCount > 0) append(" · ${last.boundPrefabClassesCount} UI")
                if (last.csLuaGlobalsCount > 0) append(" · ${last.csLuaGlobalsCount} C# Globals")
            }
        }
        items.add(StatusMenuItem("status", statusHeader, selectable = false))
        items.add(StatusMenuItem("sync", "Sync Workspace Metadata Now"))
        items.add(StatusMenuItem("wizard", "Configure .emmyrc.json Wizard..."))
        items.add(StatusMenuItem("rules", "Edit Framework String Rules (.emmy/rules.json)"))
        if (isLsp) {
            items.add(StatusMenuItem("restart", "Restart Rust Language Server"))
        }
        items.add(StatusMenuItem("settings", "EmmyLua Rust LS Settings..."))

        val step = object : BaseListPopupStep<StatusMenuItem>("EmmyLua Rust Engine", items) {
            override fun getTextFor(value: StatusMenuItem): String = value.title

            override fun isSelectable(value: StatusMenuItem): Boolean = value.selectable

            override fun onChosen(selectedValue: StatusMenuItem, finalChoice: Boolean): PopupStep<*>? {
                return doFinalStep { executeMenuItem(selectedValue.id) }
            }
        }
        return JBPopupFactory.getInstance().createListPopup(step)
    }

    private fun executeMenuItem(id: String) {
        if (project.isDisposed) return
        when (id) {
            "sync" -> {
                ProgressManager.getInstance().run(object : Task.Backgroundable(
                    project,
                    "Syncing EmmyLua workspace metadata...",
                    false
                ) {
                    override fun run(indicator: ProgressIndicator) {
                        LuaWorkspaceSyncService.getInstance(project).syncMetadataBlocking(
                            writeEmmyrcIfMissing = false,
                            forceUnity = false,
                            restartLspOnChange = true,
                            notifyUser = true
                        )
                    }
                })
            }
            "wizard" -> {
                ApplicationManager.getApplication().executeOnPooledThread {
                    val syncService = LuaWorkspaceSyncService.getInstance(project)
                    val detection = syncService.latestDetection
                        ?: syncService.detectWorkspaceBlocking()
                        ?: WorkspaceDetectionSnapshot(workspaceRoot = project.basePath.orEmpty())
                    ApplicationManager.getApplication().invokeLater {
                        if (!project.isDisposed) {
                            LuaEmmyrcWizardDialog(project, detection).show()
                        }
                    }
                }
            }
            "rules" -> {
                val basePath = project.basePath ?: return
                ApplicationManager.getApplication().executeOnPooledThread {
                    val emmyDir = java.nio.file.Paths.get(basePath, ".emmy")
                    val rulesFile = emmyDir.resolve("rules.json")
                    if (!java.nio.file.Files.isRegularFile(rulesFile)) {
                        java.nio.file.Files.createDirectories(emmyDir)
                        java.nio.file.Files.writeString(
                            rulesFile,
                            "{\n  \"stringKeyRules\": [],\n  \"eventCalls\": [],\n  \"configDirs\": []\n}\n",
                            java.nio.charset.StandardCharsets.UTF_8
                        )
                    }
                    val vf = com.intellij.openapi.vfs.LocalFileSystem.getInstance()
                        .refreshAndFindFileByNioFile(rulesFile) ?: return@executeOnPooledThread
                    ApplicationManager.getApplication().invokeLater {
                        if (!project.isDisposed) {
                            com.intellij.openapi.fileEditor.FileEditorManager.getInstance(project)
                                .openFile(vf, true)
                        }
                    }
                }
            }
            "restart" -> {
                LuaLspLifecycleBridge.instance.restart(project)
                statusBar?.updateWidget(ID())
            }
            "settings" -> {
                ShowSettingsUtil.getInstance().showSettingsDialog(project, LuaLspSettingsConfigurable::class.java)
            }
        }
    }
}

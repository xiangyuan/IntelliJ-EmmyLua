package com.tang.intellij.lua.lsp

import com.intellij.openapi.Disposable
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.fileEditor.FileEditorManagerEvent
import com.intellij.openapi.fileEditor.FileEditorManagerListener
import com.intellij.openapi.options.ShowSettingsUtil
import com.intellij.openapi.progress.ProgressIndicator
import com.intellij.openapi.progress.ProgressManager
import com.intellij.openapi.progress.Task
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.popup.JBPopupFactory
import com.intellij.openapi.ui.popup.ListPopup
import com.intellij.openapi.ui.popup.PopupStep
import com.intellij.openapi.ui.popup.util.BaseListPopupStep
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.openapi.wm.StatusBar
import com.intellij.openapi.wm.StatusBarWidget
import com.intellij.openapi.wm.StatusBarWidgetFactory
import com.intellij.openapi.wm.WindowManager
import com.intellij.util.Alarm
import com.tang.intellij.lua.lang.LuaIcons
import javax.swing.Icon

/**
 * Bottom status bar indicator (`EmmyLua LS`) providing live Rust Language Server status,
 * active-file Unity Prefab binding badge (`GameInit.prefab (13)`), metadata summary,
 * and 1-click quick actions.
 */
class LuaLspStatusBarWidgetFactory : StatusBarWidgetFactory {

    override fun getId(): String = WIDGET_ID

    override fun getDisplayName(): String = "EmmyLua Rust Language Server"

    override fun isAvailable(project: Project): Boolean = !project.isDisposed

    override fun isEnabledByDefault(): Boolean = true

    override fun createWidget(project: Project): StatusBarWidget = LuaLspStatusBarWidget(project)

    override fun disposeWidget(widget: StatusBarWidget) {
        widget.dispose()
    }

    override fun canBeEnabledOn(statusBar: StatusBar): Boolean = true

    companion object {
        const val WIDGET_ID = "EmmyLua.LspStatusWidget"

        fun updateNow(project: Project) {
            if (project.isDisposed) return
            ApplicationManager.getApplication().invokeLater {
                if (!project.isDisposed) {
                    WindowManager.getInstance().getStatusBar(project)?.updateWidget(WIDGET_ID)
                }
            }
        }

        /**
         * Triggers a few staggered refreshes after LSP startup/restart so the status bar
         * flips live from `Starting` -> `Running` without any background polling loop.
         */
        fun scheduleRefresh(project: Project) {
            if (project.isDisposed) return
            updateNow(project)
            val app = ApplicationManager.getApplication()
            app.executeOnPooledThread {
                for (delayMs in longArrayOf(600L, 1800L, 4500L)) {
                    try {
                        Thread.sleep(delayMs)
                    } catch (_: InterruptedException) {
                        return@executeOnPooledThread
                    }
                    if (project.isDisposed) return@executeOnPooledThread
                    updateNow(project)
                    if (LuaLspLifecycleBridge.instance.isRunning(project)) {
                        return@executeOnPooledThread
                    }
                }
            }
        }
    }
}

private data class StatusMenuItem(
    val id: String,
    val title: String,
    val icon: Icon? = null,
    val selectable: Boolean = true,
    val prefabClassName: String? = null,
    val prefabLinks: List<PrefabClassLinkData> = emptyList()
)

private class LuaLspStatusBarWidget(private val project: Project) :
    StatusBarWidget, StatusBarWidget.MultipleTextValuesPresentation, Disposable {

    private var statusBar: StatusBar? = null
    private val refreshAlarm = Alarm(Alarm.ThreadToUse.SWING_THREAD, this)

    override fun ID(): String = LuaLspStatusBarWidgetFactory.WIDGET_ID

    override fun getPresentation(): StatusBarWidget.WidgetPresentation = this

    override fun install(statusBar: StatusBar) {
        this.statusBar = statusBar

        // Listen for editor tab switches so we immediately display active-file Unity Prefab info
        val conn = project.messageBus.connect(this)
        conn.subscribe(FileEditorManagerListener.FILE_EDITOR_MANAGER, object : FileEditorManagerListener {
            override fun selectionChanged(event: FileEditorManagerEvent) {
                requestUpdate()
            }

            override fun fileOpened(source: FileEditorManager, file: VirtualFile) {
                requestUpdate()
            }
        })

        // Critical: IntelliJ's MultipleTextValues wrapper does NOT call setText()/setIcon() in its
        // constructor — only in beforeUpdate()! Calling updateWidget immediately makes the widget
        // render visibly on the very first frame.
        requestUpdate()
        refreshAlarm.addRequest({ requestUpdate() }, 1500)
        refreshAlarm.addRequest({ requestUpdate() }, 5000)
    }

    override fun dispose() {
        refreshAlarm.cancelAllRequests()
        statusBar = null
    }

    private fun requestUpdate() {
        val bar = statusBar ?: return
        if (project.isDisposed) return
        ApplicationManager.getApplication().invokeLater {
            if (!project.isDisposed) {
                bar.updateWidget(ID())
            }
        }
    }

    private fun currentActivePrefabs(): List<Pair<String, List<PrefabClassLinkData>>> {
        if (project.isDisposed) return emptyList()
        val vf = FileEditorManager.getInstance(project).selectedFiles.firstOrNull() ?: return emptyList()
        if (!LuaAnalysisEngineMode.isLuaVirtualFile(vf)) return emptyList()
        return LuaSourceIndexService.getInstance(project).getBoundPrefabsForFile(vf)
    }

    override fun getIcon(): Icon {
        if (!project.isDisposed && currentActivePrefabs().isNotEmpty()) {
            return LuaIcons.UNITY_PREFAB
        }
        return LuaIcons.FILE
    }

    override fun getSelectedValue(): String {
        if (project.isDisposed) return "EmmyLua"
        if (!LuaAnalysisEngineMode.isLspActive(project)) {
            return "EmmyLua: Legacy PSI"
        }
        val syncService = LuaWorkspaceSyncService.getInstance(project)
        if (syncService.isSyncing) {
            return "EmmyLua LS: Syncing..."
        }

        // Context-aware highlight: if the active Lua tab is a Unity UI class bound to a Prefab,
        // display the bound Prefab & LuaOutlet count right on the status bar!
        val activePrefabs = currentActivePrefabs()
        if (activePrefabs.isNotEmpty()) {
            val firstLinks = activePrefabs[0].second
            val first = firstLinks[0]
            return if (firstLinks.size == 1) {
                if (first.outletCount > 0) {
                    "EmmyLua · ${first.prefabName}.prefab (${first.outletCount})"
                } else {
                    "EmmyLua · ${first.prefabName}.prefab"
                }
            } else {
                "EmmyLua · ${firstLinks.size} Prefabs"
            }
        }

        val running = LuaLspLifecycleBridge.instance.isRunning(project)
        val res = syncService.latestSyncResult
        val index = LuaSourceIndexService.getInstance(project).getIndex()
        val uiCount = res?.boundPrefabClassesCount?.takeIf { it > 0 } ?: index.classPrefabs.size
        val csCbCount = index.csLuaCallbacks.size
        return when {
            running && uiCount > 0 -> "EmmyLua LS · $uiCount UI"
            running && res != null && res.success && res.oopClassesCount > 0 ->
                "EmmyLua LS · ${res.oopClassesCount} OOP"
            uiCount > 0 && csCbCount > 0 -> "EmmyLua LS · $uiCount UI"
            running -> "EmmyLua LS: Ready"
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
        val state = if (syncService.isSyncing) "Syncing metadata..." else if (running) "Running" else "Standby (opens on .lua)"
        val activePrefabs = currentActivePrefabs()
        val activeInfo = if (activePrefabs.isNotEmpty()) {
            val (cls, links) = activePrefabs[0]
            val p = links[0]
            "\nActive UI: $cls ⇄ ${p.prefabName}.prefab (${p.outletCount} LuaOutlets)"
        } else {
            ""
        }
        val details = syncService.latestSyncResult?.message ?: "Click for quick actions"
        return "EmmyLua Rust LS ($state)$activeInfo\n$details"
    }

    override fun getPopup(): ListPopup {
        val syncService = LuaWorkspaceSyncService.getInstance(project)
        val isLsp = LuaAnalysisEngineMode.isLspActive(project)
        val running = isLsp && LuaLspLifecycleBridge.instance.isRunning(project)
        val last = syncService.latestSyncResult
        val index = LuaSourceIndexService.getInstance(project).getIndex()
        val uiCount = last?.boundPrefabClassesCount?.takeIf { it > 0 } ?: index.classPrefabs.size

        val items = mutableListOf<StatusMenuItem>()
        val statusHeader = buildString {
            append(if (!isLsp) "Mode: Legacy PSI" else if (running) "Rust LS: Running" else "Rust LS: Standby")
            if (last != null && last.success && last.elapsedMs >= 0) {
                append(" (${last.elapsedMs}ms)")
            }
            if (uiCount > 0) append(" · $uiCount UI")
            if (last != null && last.csLuaGlobalsCount > 0) append(" · ${last.csLuaGlobalsCount} C# Globals")
            if (index.csLuaCallbacks.isNotEmpty()) append(" · ${index.csLuaCallbacks.size} C# Callbacks")
        }
        items.add(StatusMenuItem("status", statusHeader, icon = LuaIcons.FILE, selectable = false))

        // Direct 1-click interactive Unity Prefab Inspector for active Lua UI class!
        val activePrefabs = currentActivePrefabs()
        for ((cls, links) in activePrefabs) {
            val first = links.firstOrNull() ?: continue
            val outletSuffix = if (first.outletCount > 0) " (${first.outletCount} outlets)" else ""
            val title = if (links.size == 1) {
                "Inspect Unity Prefab: ${first.prefabName}.prefab$outletSuffix  [$cls]"
            } else {
                "Inspect Unity Prefabs (${links.size} bound)  [$cls]"
            }
            items.add(
                StatusMenuItem(
                    id = "open_prefab",
                    title = title,
                    icon = LuaIcons.UNITY_PREFAB,
                    selectable = true,
                    prefabClassName = cls,
                    prefabLinks = links
                )
            )
        }

        items.add(StatusMenuItem("sync", "Sync Workspace Metadata Now"))
        items.add(StatusMenuItem("wizard", "Configure .emmyrc.json Wizard..."))
        items.add(StatusMenuItem("rules", "Edit Framework String Rules (.emmy/rules.json)"))
        if (isLsp) {
            items.add(StatusMenuItem("restart", "Restart Rust Language Server"))
        }
        items.add(StatusMenuItem("settings", "EmmyLua Rust LS Settings..."))

        val step = object : BaseListPopupStep<StatusMenuItem>("EmmyLua Rust Engine", items) {
            override fun getTextFor(value: StatusMenuItem): String = value.title

            override fun getIconFor(value: StatusMenuItem): Icon? = value.icon

            override fun isSelectable(value: StatusMenuItem): Boolean = value.selectable

            override fun onChosen(selectedValue: StatusMenuItem, finalChoice: Boolean): PopupStep<*>? {
                return doFinalStep { executeMenuItem(selectedValue) }
            }
        }
        return JBPopupFactory.getInstance().createListPopup(step)
    }

    private fun executeMenuItem(item: StatusMenuItem) {
        if (project.isDisposed) return
        when (item.id) {
            "open_prefab" -> {
                if (item.prefabLinks.isEmpty()) return
                ApplicationManager.getApplication().invokeLater {
                    if (!project.isDisposed) {
                        LuaUnityPrefabInspectorPopup.show(
                            project = project,
                            className = item.prefabClassName.orEmpty(),
                            prefabs = item.prefabLinks
                        )
                    }
                }
            }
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
                            FileEditorManager.getInstance(project).openFile(vf, true)
                        }
                    }
                }
            }
            "restart" -> {
                LuaLspLifecycleBridge.instance.restart(project)
                LuaLspStatusBarWidgetFactory.scheduleRefresh(project)
            }
            "settings" -> {
                ShowSettingsUtil.getInstance().showSettingsDialog(project, LuaLspSettingsConfigurable::class.java)
            }
        }
    }
}

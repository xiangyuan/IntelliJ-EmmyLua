package com.tang.intellij.lua.lsp

import com.google.gson.Gson
import com.google.gson.JsonObject
import com.intellij.codeInsight.daemon.DaemonCodeAnalyzer
import com.intellij.execution.configurations.GeneralCommandLine
import com.intellij.execution.process.CapturingProcessHandler
import com.intellij.notification.NotificationGroupManager
import com.intellij.notification.NotificationType
import com.intellij.openapi.Disposable
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.components.Service
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project
import com.intellij.openapi.startup.ProjectActivity
import com.intellij.openapi.util.SystemInfo
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFileManager
import com.intellij.openapi.vfs.newvfs.BulkFileListener
import com.intellij.openapi.vfs.newvfs.events.VFileEvent
import com.intellij.openapi.wm.WindowManager
import com.intellij.util.Alarm
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Paths
import java.util.concurrent.atomic.AtomicBoolean

data class SuggestedStringRuleSnapshot(
    val call: String = "",
    val targetTemplates: List<String> = emptyList(),
    val sampleKeys: List<String> = emptyList(),
    val hitCount: Int = 0
)

data class WorkspaceDetectionSnapshot(
    val workspaceRoot: String = "",
    val isUnityProject: Boolean = false,
    val unityRoot: String? = null,
    val unityVersion: String? = null,
    val hasXlua: Boolean = false,
    val xluaGenDirs: List<String> = emptyList(),
    val luaFileCount: Int = 0,
    val luaTxtFileCount: Int = 0,
    val extensions: List<String> = listOf(".lua"),
    val suggestedLuaVersion: String = "Lua5.4",
    val luaSourceRoots: List<String> = emptyList(),
    val requirePatterns: List<String> = emptyList(),
    val requireLikeFunctions: List<String> = emptyList(),
    val preferredAutoRequireFunction: String = "require",
    val detectedOopFactories: List<String> = emptyList(),
    val suggestedStringRules: List<SuggestedStringRuleSnapshot> = emptyList(),
    val suggestedEventCalls: List<String> = emptyList(),
    val hasEmmyrc: Boolean = false,
    val hasLuarc: Boolean = false,
    val hasRulesJson: Boolean = false,
    val hasUnityEditorApiStubs: Boolean = false,
    val hasGeneratedMeta: Boolean = false
)

data class SyncExecutionResult(
    val success: Boolean,
    val message: String,
    val oopClassesCount: Int = 0,
    val unityTypesCount: Int = 0,
    val csLuaGlobalsCount: Int = 0,
    val boundPrefabClassesCount: Int = 0,
    val boundOutletFieldsCount: Int = 0,
    val elapsedMs: Long = -1L,
    val changed: Boolean = false,
    val detection: WorkspaceDetectionSnapshot? = null
)

@Service(Service.Level.PROJECT)
class LuaWorkspaceSyncService(private val project: Project) : Disposable {
    private val log = Logger.getInstance(LuaWorkspaceSyncService::class.java)
    private val gson = Gson()
    private val debounceAlarm = Alarm(Alarm.ThreadToUse.POOLED_THREAD, this)
    private val running = AtomicBoolean(false)

    @Volatile
    var latestDetection: WorkspaceDetectionSnapshot? = null
        private set

    @Volatile
    var latestSyncResult: SyncExecutionResult? = null
        private set

    val isSyncing: Boolean
        get() = running.get()

    init {
        val connection = project.messageBus.connect(this)
        connection.subscribe(VirtualFileManager.VFS_CHANGES, object : BulkFileListener {
            override fun after(events: MutableList<out VFileEvent>) {
                if (project.isDisposed || !LuaAnalysisEngineMode.isLspActive(project)) return
                val basePath = project.basePath ?: return
                val settings = LuaLspSettings.instance
                if (!settings.enableOopSynthesis && !settings.autoSyncUnityMetadata) return

                var shouldSync = false
                var nonLuaMetadataChanged = false
                var unityEditorApiChanged = false
                for (event in events) {
                    val path = event.path
                    if (!path.startsWith(basePath, ignoreCase = SystemInfo.isWindows)) continue
                    if (path.contains("/.emmy/generated/") || path.contains("\\.emmy\\generated\\")) {
                        continue
                    }
                    if (path.contains("/.emmy/unity-api/") || path.contains("\\.emmy\\unity-api\\")) {
                        unityEditorApiChanged = true
                        nonLuaMetadataChanged = true
                        shouldSync = true
                        break
                    }
                    val lower = path.lowercase()
                    if (lower.endsWith("/.emmy/rules.json") || lower.endsWith("\\.emmy\\rules.json") ||
                        lower.endsWith("/.emmy/runtime-snapshot.json") || lower.endsWith("\\.emmy\\runtime-snapshot.json")
                    ) {
                        nonLuaMetadataChanged = true
                        shouldSync = true
                        break
                    }
                    if (settings.enableOopSynthesis && (lower.endsWith(".lua") || lower.endsWith(".lua.txt"))) {
                        shouldSync = true
                        // keep scanning to see if any non-lua asset also changed
                    }
                    if (settings.autoSyncUnityMetadata &&
                        (lower.endsWith(".cs") || lower.endsWith(".dll") ||
                            lower.endsWith(".prefab") || lower.endsWith(".unity"))
                    ) {
                        nonLuaMetadataChanged = true
                        shouldSync = true
                        break
                    }
                    if (lower.endsWith(".proto") || lower.endsWith(".sproto") || lower.endsWith(".csv")) {
                        nonLuaMetadataChanged = true
                        shouldSync = true
                        break
                    }
                }

                if (shouldSync) {
                    // Use a calmer 8s debounce for routine `.lua` auto-saves during active typing
                    // so we never churn CPU or interrupt code completion; keep C#/Prefab/Rules snappy at 2.5s.
                    val delay = if (nonLuaMetadataChanged) 2500 else 8000
                    scheduleSync(delayMs = delay, restartIfChanged = unityEditorApiChanged)
                }
            }
        })
    }

    fun scheduleSync(delayMs: Int = 2500, restartIfChanged: Boolean = false) {
        if (project.isDisposed) return
        debounceAlarm.cancelAllRequests()
        debounceAlarm.addRequest({
            syncMetadataBlocking(
                writeEmmyrcIfMissing = false,
                forceUnity = false,
                restartLspOnChange = restartIfChanged,
                notifyUser = false
            )
        }, delayMs)
    }

    fun detectWorkspaceBlocking(): WorkspaceDetectionSnapshot? {
        val basePath = project.basePath ?: return null
        val binary = LuaLspBinaryLocator.findServerBinary()
        if (binary != null && LuaLspBinaryLocator.supportsExtensionSubcommands(binary)) {
            val cmd = GeneralCommandLine(binary.toString(), "detect", basePath)
                .withCharset(StandardCharsets.UTF_8)
            val output = runCommandQuietly(cmd, timeoutMs = 15_000)
            if (output != null) {
                try {
                    val parsed = gson.fromJson(output, WorkspaceDetectionSnapshot::class.java)
                    if (parsed != null) {
                        latestDetection = parsed
                        return parsed
                    }
                } catch (t: Throwable) {
                    log.warn("Failed to parse emmy_luals detect output", t)
                }
            }
        }
        // Lightweight fallback detection if custom binary isn't installed yet
        val root = Paths.get(basePath)
        val enclosingUnity = LuaUnityExporterInstaller.findEnclosingUnityRoot(root)
        val isUnity = enclosingUnity != null
        val snapshot = WorkspaceDetectionSnapshot(
            workspaceRoot = basePath,
            isUnityProject = isUnity,
            unityRoot = enclosingUnity?.toString(),
            hasXlua = isUnity && (Files.isDirectory(root.resolve("XLua")) || Files.isDirectory(enclosingUnity.resolve("Assets/XLua"))),
            extensions = if (enclosingUnity == root) listOf(".lua", ".lua.txt") else listOf(".lua"),
            hasEmmyrc = Files.isRegularFile(root.resolve(".emmyrc.json")),
            hasLuarc = Files.isRegularFile(root.resolve(".luarc.json")),
            hasUnityEditorApiStubs = Files.isDirectory(root.resolve(".emmy/unity-api")),
            hasGeneratedMeta = Files.isDirectory(root.resolve(".emmy/generated"))
        )
        latestDetection = snapshot
        return snapshot
    }

    fun syncMetadataAsync(
        writeEmmyrcIfMissing: Boolean = false,
        forceUnity: Boolean = false,
        restartLspOnChange: Boolean = true,
        notifyUser: Boolean = true,
        onComplete: ((SyncExecutionResult) -> Unit)? = null
    ) {
        ApplicationManager.getApplication().executeOnPooledThread {
            val result = syncMetadataBlocking(
                writeEmmyrcIfMissing = writeEmmyrcIfMissing,
                forceUnity = forceUnity,
                restartLspOnChange = restartLspOnChange,
                notifyUser = notifyUser
            )
            onComplete?.invoke(result)
        }
    }

    fun syncMetadataBlocking(
        writeEmmyrcIfMissing: Boolean = false,
        forceUnity: Boolean = false,
        restartLspOnChange: Boolean = true,
        notifyUser: Boolean = false
    ): SyncExecutionResult {
        if (project.isDisposed) {
            return SyncExecutionResult(false, "Project is disposed.")
        }
        val basePath = project.basePath
            ?: return SyncExecutionResult(false, "Project has no base directory.")
        val binary = LuaLspBinaryLocator.findServerBinary()
            ?: return SyncExecutionResult(false, "emmy_luals binary not found. Configure path in Settings -> EmmyLua -> Rust Language Server.")
        if (!LuaLspBinaryLocator.supportsExtensionSubcommands(binary)) {
            return SyncExecutionResult(
                false,
                "Configured binary '${binary.fileName}' does not support emmy_luals extension subcommands (sync-meta)."
            )
        }
        if (!running.compareAndSet(false, true)) {
            return SyncExecutionResult(false, "Metadata sync is already running.")
        }
        updateStatusBarWidget()

        try {
            val settings = LuaLspSettings.instance
            val args = mutableListOf(binary.toString(), "sync-meta", basePath)
            val factories = settings.oopFactoryList()
            if (factories.isNotEmpty()) {
                args.add("--oop-factories")
                args.add(factories.joinToString(","))
            }
            if (forceUnity) {
                args.add("--unity")
            }
            if (writeEmmyrcIfMissing) {
                args.add("--write-emmyrc")
            }

            val cmd = GeneralCommandLine(args).withCharset(StandardCharsets.UTF_8)
            val stdout = runCommandQuietly(cmd, timeoutMs = 60_000)
                ?: return SyncExecutionResult(false, "emmy_luals sync-meta failed or timed out.")

            val rootJson = gson.fromJson(stdout, JsonObject::class.java)
            val detection = rootJson.get("detection")?.let {
                gson.fromJson(it, WorkspaceDetectionSnapshot::class.java)
            }
            if (detection != null) {
                latestDetection = detection
            }

            val oopObj = rootJson.getAsJsonObject("oop")
            val oopCount = oopObj?.getAsJsonArray("synthesizedClasses")?.size() ?: 0
            val oopChanged = oopObj?.get("changed")?.asBoolean ?: false

            val unityObj = if (rootJson.has("unity") && !rootJson.get("unity").isJsonNull) {
                rootJson.getAsJsonObject("unity")
            } else {
                null
            }
            val unityCount = unityObj?.get("extractedTypes")?.asInt ?: 0
            val unityDlls = unityObj?.get("scannedDlls")?.asInt ?: 0
            val csLuaGlobalsCount = unityObj?.get("csLuaGlobals")?.asInt ?: 0
            val unityChanged = unityObj?.get("changed")?.asBoolean ?: false

            val staticInferObj = rootJson.getAsJsonObject("staticInfer")
            val callSiteParams = staticInferObj?.get("callSiteInferredParams")?.asInt ?: 0
            val duckParams = staticInferObj?.get("duckTypeInferredParams")?.asInt ?: 0
            val staticChanged = staticInferObj?.get("changed")?.asBoolean ?: false

            val stringRulesObj = rootJson.getAsJsonObject("stringRules")
            val stringOverloads = stringRulesObj?.get("generatedOverloads")?.asInt ?: 0
            val stringChanged = stringRulesObj?.get("changed")?.asBoolean ?: false

            val protosObj = rootJson.getAsJsonObject("protos")
            val protoCount = protosObj?.get("messagesCount")?.asInt ?: 0
            val protoChanged = protosObj?.get("changed")?.asBoolean ?: false

            val configsObj = rootJson.getAsJsonObject("configs")
            val configCount = configsObj?.get("scannedTables")?.asInt ?: 0
            val configChanged = configsObj?.get("changed")?.asBoolean ?: false

            val prefabsObj = if (rootJson.has("prefabs") && !rootJson.get("prefabs").isJsonNull) {
                rootJson.getAsJsonObject("prefabs")
            } else {
                null
            }
            val prefabNodes = prefabsObj?.get("extractedNodes")?.asInt ?: 0
            val boundPrefabClasses = prefabsObj?.get("boundLuaClasses")?.asInt ?: 0
            val boundOutletFields = prefabsObj?.get("boundOutletFields")?.asInt ?: 0
            val prefabChanged = prefabsObj?.get("changed")?.asBoolean ?: false

            val snapObj = rootJson.getAsJsonObject("runtimeSnapshot")
            val snapChanged = snapObj?.get("changed")?.asBoolean ?: false

            val sourceIndexChanged = rootJson.get("sourceIndexChanged")?.asBoolean ?: false
            val emmyrcWritten = rootJson.get("emmyrcWritten")?.asBoolean ?: false
            val elapsedMs = rootJson.get("elapsedMs")?.asLong ?: -1L
            val cacheHitsArr = rootJson.getAsJsonArray("cacheHits")
            val cacheHitsCount = cacheHitsArr?.size() ?: 0

            val stubsChanged = oopChanged || unityChanged || staticChanged || stringChanged ||
                protoChanged || configChanged || prefabChanged || snapChanged || emmyrcWritten
            val anyChanged = stubsChanged || sourceIndexChanged
            val isFirstSync = latestSyncResult == null

            // Only refresh IntelliJ VFS for `.emmy/generated` when actual `.d.lua` / `.emmyrc.json`
            // files changed! Refreshing VFS on `source_index.json`-only edits forces Rider into Dumb Mode
            // during active typing even though `LuaSourceIndexService` reads `source_index.json` via NIO.
            if (stubsChanged) {
                val genPath = Paths.get(basePath, ".emmy", "generated")
                LocalFileSystem.getInstance().refreshAndFindFileByNioFile(genPath)?.refresh(true, true)
                if ((restartLspOnChange || emmyrcWritten) && LuaAnalysisEngineMode.isLspActive(project)) {
                    LuaLspLifecycleBridge.instance.restart(project)
                }
            }
            if (sourceIndexChanged || isFirstSync) {
                LuaSourceIndexService.getInstance(project).reloadAsync(
                    refreshEditorsWhenLoaded = isFirstSync || prefabChanged || unityChanged || oopChanged
                )
            } else if (prefabChanged || unityChanged || oopChanged) {
                ApplicationManager.getApplication().invokeLater {
                    if (!project.isDisposed) {
                        DaemonCodeAnalyzer.getInstance(project).restart()
                    }
                }
            }

            // Warm VFS handle for enclosing parent Unity Assets/ when opened in a Lua subfolder
            val parentUnityRoot = detection?.unityRoot
            if (!parentUnityRoot.isNullOrBlank() && !isSamePath(parentUnityRoot, basePath)) {
                val parentAssets = Paths.get(parentUnityRoot, "Assets")
                if (Files.isDirectory(parentAssets)) {
                    LocalFileSystem.getInstance().refreshAndFindFileByNioFile(parentAssets)
                }
            }

            val summary = buildString {
                append("Synced ")
                append(oopCount)
                append(" OOP class(es)")
                val inferredTotal = callSiteParams + duckParams
                if (inferredTotal > 0) {
                    append(", ")
                    append(inferredTotal)
                    append(" inferred param(s)")
                }
                if (stringOverloads > 0) {
                    append(", ")
                    append(stringOverloads)
                    append(" rule overload(s)")
                }
                if (unityObj != null) {
                    append(", ")
                    append(unityCount)
                    append(" C# type(s)")
                    if (unityDlls > 0) append(" ($unityDlls DLL)")
                    if (csLuaGlobalsCount > 0) append(", $csLuaGlobalsCount C# global(s)")
                }
                if (protoCount > 0) append(", $protoCount proto msg(s)")
                if (configCount > 0) append(", $configCount config table(s)")
                if (boundPrefabClasses > 0) {
                    append(", $boundPrefabClasses UI class(es) ($boundOutletFields outlet(s))")
                } else if (prefabNodes > 0) {
                    append(", $prefabNodes prefab UI node(s)")
                }
                if (emmyrcWritten) append(", created .emmyrc.json")
                if (elapsedMs >= 0) {
                    append(" in ${elapsedMs}ms")
                    if (cacheHitsCount > 0) append(" (${cacheHitsCount} cached)")
                }
                append(if (anyChanged) " (updated)." else " (up to date).")
            }

            if (notifyUser) {
                notify(summary, NotificationType.INFORMATION)
            }
            val execResult = SyncExecutionResult(
                success = true,
                message = summary,
                oopClassesCount = oopCount,
                unityTypesCount = unityCount,
                csLuaGlobalsCount = csLuaGlobalsCount,
                boundPrefabClassesCount = boundPrefabClasses,
                boundOutletFieldsCount = boundOutletFields,
                elapsedMs = elapsedMs,
                changed = anyChanged,
                detection = detection
            )
            latestSyncResult = execResult
            return execResult
        } catch (t: Throwable) {
            log.warn("Failed to run emmy_luals sync-meta", t)
            val err = "Metadata sync failed: ${t.message}"
            if (notifyUser) {
                notify(err, NotificationType.WARNING)
            }
            val failResult = SyncExecutionResult(false, err)
            latestSyncResult = failResult
            return failResult
        } finally {
            running.set(false)
            updateStatusBarWidget()
        }
    }

    private fun updateStatusBarWidget() {
        if (project.isDisposed) return
        ApplicationManager.getApplication().invokeLater {
            if (!project.isDisposed) {
                WindowManager.getInstance().getStatusBar(project)
                    ?.updateWidget(LuaLspStatusBarWidgetFactory.WIDGET_ID)
            }
        }
    }

    private fun runCommandQuietly(cmd: GeneralCommandLine, timeoutMs: Int): String? {
        return try {
            val handler = CapturingProcessHandler(cmd)
            val output = handler.runProcess(timeoutMs)
            if (output.exitCode == 0) {
                output.stdout
            } else {
                log.warn("Command ${cmd.commandLineString} exited with ${output.exitCode}: ${output.stderr}")
                null
            }
        } catch (t: Throwable) {
            log.warn("Command execution failed: ${cmd.commandLineString}", t)
            null
        }
    }

    private fun notify(message: String, type: NotificationType) {
        try {
            NotificationGroupManager.getInstance()
                .getNotificationGroup("EmmyLua.LSP")
                ?.createNotification("EmmyLua Rust Engine", message, type)
                ?.notify(project)
        } catch (_: Throwable) {
            log.info("EmmyLua notification: $message")
        }
    }

    override fun dispose() {
        debounceAlarm.cancelAllRequests()
    }

    private fun isSamePath(a: String?, b: String?): Boolean {
        if (a.isNullOrBlank() || b.isNullOrBlank()) return false
        val na = a.replace('\\', '/').trimEnd('/')
        val nb = b.replace('\\', '/').trimEnd('/')
        return na.equals(nb, ignoreCase = SystemInfo.isWindows)
    }

    companion object {
        fun getInstance(project: Project): LuaWorkspaceSyncService {
            return project.getService(LuaWorkspaceSyncService::class.java)
        }
    }
}

class LuaWorkspaceStartupActivity : ProjectActivity {
    override suspend fun execute(project: Project) {
        if (project.isDisposed || project.isDefault) return
        if (!LuaAnalysisEngineMode.isLspActive(project)) return

        // Pre-warm cached `source_index.json` asynchronously so gutter icons & status bar are instant
        LuaSourceIndexService.getInstance(project).reloadAsync(refreshEditorsWhenLoaded = true)

        val syncService = LuaWorkspaceSyncService.getInstance(project)
        val settings = LuaLspSettings.instance
        if (settings.enableOopSynthesis || settings.autoSyncUnityMetadata) {
            // Only force an LSP restart on startup if `.emmy/generated` did not exist yet
            // (so `emmylua_ls` mounts the newly created library folder). When it already exists,
            // `emmylua_ls` already watches `.emmy/generated` and reloads stubs incrementally
            // without double-indexing the entire workspace!
            val hadGeneratedDir = project.basePath?.let {
                Files.isDirectory(Paths.get(it, ".emmy", "generated"))
            } ?: false
            syncService.syncMetadataAsync(
                writeEmmyrcIfMissing = false,
                forceUnity = false,
                restartLspOnChange = !hadGeneratedDir,
                notifyUser = false
            )
        } else {
            ApplicationManager.getApplication().executeOnPooledThread {
                syncService.detectWorkspaceBlocking()
            }
        }
    }
}

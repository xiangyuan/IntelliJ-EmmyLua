package com.tang.intellij.lua.lsp

import com.intellij.execution.configurations.GeneralCommandLine
import com.intellij.execution.process.CapturingProcessHandler
import com.intellij.notification.NotificationGroupManager
import com.intellij.notification.NotificationType
import com.intellij.openapi.actionSystem.ActionUpdateThread
import com.intellij.openapi.actionSystem.AnAction
import com.intellij.openapi.actionSystem.AnActionEvent
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.fileChooser.FileChooser
import com.intellij.openapi.fileChooser.FileChooserDescriptorFactory
import com.intellij.openapi.fileEditor.FileEditorManager
import com.intellij.openapi.project.DumbAware
import com.intellij.openapi.ui.Messages
import com.intellij.openapi.vfs.LocalFileSystem
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Paths

class ConfigureEmmyrcWizardAction : AnAction(), DumbAware {
    override fun getActionUpdateThread(): ActionUpdateThread = ActionUpdateThread.BGT

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val syncService = LuaWorkspaceSyncService.getInstance(project)
        ApplicationManager.getApplication().executeOnPooledThread {
            val detection = syncService.detectWorkspaceBlocking() ?: WorkspaceDetectionSnapshot(
                workspaceRoot = project.basePath.orEmpty()
            )
            ApplicationManager.getApplication().invokeLater {
                if (!project.isDisposed) {
                    LuaEmmyrcWizardDialog(project, detection).show()
                }
            }
        }
    }
}

class SyncLuaWorkspaceMetadataAction : AnAction(), DumbAware {
    override fun getActionUpdateThread(): ActionUpdateThread = ActionUpdateThread.BGT

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        LuaWorkspaceSyncService.getInstance(project).syncMetadataAsync(
            writeEmmyrcIfMissing = false,
            forceUnity = false,
            restartLspOnChange = true,
            notifyUser = true
        )
    }
}

class InstallUnityApiExporterAction : AnAction(), DumbAware {
    override fun getActionUpdateThread(): ActionUpdateThread = ActionUpdateThread.BGT

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val result = LuaUnityExporterInstaller.installToUnityProject(project)
        val type = if (result.success) NotificationType.INFORMATION else NotificationType.WARNING
        try {
            NotificationGroupManager.getInstance()
                .getNotificationGroup("EmmyLua.LSP")
                ?.createNotification("EmmyLua Unity xLua Exporter", result.message, type)
                ?.notify(project)
        } catch (_: Throwable) {
            if (result.success) {
                Messages.showInfoMessage(project, result.message, "EmmyLua Unity xLua Exporter")
            } else {
                Messages.showWarningDialog(project, result.message, "EmmyLua Unity xLua Exporter")
            }
        }
    }
}

class RestartLuaLspAction : AnAction(), DumbAware {
    override fun getActionUpdateThread(): ActionUpdateThread = ActionUpdateThread.BGT

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        if (!LuaAnalysisEngineMode.isLspActive(project)) {
            Messages.showInfoMessage(
                project,
                "Rust Language Server is not active. Check Settings -> EmmyLua -> Rust Language Server.",
                "EmmyLua Rust Engine"
            )
            return
        }
        LuaLspLifecycleBridge.instance.restart(project)
    }
}

class EditFrameworkRulesAction : AnAction(), DumbAware {
    override fun getActionUpdateThread(): ActionUpdateThread = ActionUpdateThread.BGT

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val basePath = project.basePath ?: return
        val emmyDir = Paths.get(basePath, ".emmy")
        val rulesFile = emmyDir.resolve("rules.json")
        if (!Files.isRegularFile(rulesFile)) {
            Files.createDirectories(emmyDir)
            Files.writeString(rulesFile, DEFAULT_RULES_JSON, StandardCharsets.UTF_8)
        }
        val vf = LocalFileSystem.getInstance().refreshAndFindFileByNioFile(rulesFile) ?: return
        ApplicationManager.getApplication().invokeLater {
            if (!project.isDisposed) {
                FileEditorManager.getInstance(project).openFile(vf, true)
            }
        }
    }

    companion object {
        private val DEFAULT_RULES_JSON = """
            {
              "stringKeyRules": [
                { "call": "GetMgr", "targetTemplates": ["{Key}Manager", "{Key}Mgr", "{Key}"], "argIndex": 0 },
                { "call": "Mgr.Get", "targetTemplates": ["{Key}Manager", "{Key}Mgr", "{Key}"], "argIndex": 0 },
                { "call": "ModuleMgr.Get", "targetTemplates": ["{Key}Module", "{Key}Manager", "{Key}"], "argIndex": 0 },
                { "call": "UIMgr:Open", "targetTemplates": ["{Key}", "UI{Key}", "{Key}Panel", "{Key}View"], "argIndex": 0 },
                { "call": "UIMgr:Get", "targetTemplates": ["{Key}", "UI{Key}", "{Key}Panel", "{Key}View"], "argIndex": 0 }
              ],
              "eventRules": {
                "calls": ["Event.Emit", "Event.On", "EventSystem.Emit", "EventSystem.On", "EventMgr:Dispatch"]
              },
              "configDirs": [],
              "protoDirs": []
            }
        """.trimIndent() + "\n"
    }
}

class ImportRuntimeSnapshotAction : AnAction(), DumbAware {
    override fun getActionUpdateThread(): ActionUpdateThread = ActionUpdateThread.EDT

    override fun actionPerformed(e: AnActionEvent) {
        val project = e.project ?: return
        val basePath = project.basePath ?: return
        val descriptor = FileChooserDescriptorFactory.createSingleFileDescriptor("json")
            .withTitle("Select Team Runtime Snapshot JSON")
            .withDescription("Merge a CI or teammate runtime-snapshot.json into .emmy/runtime-snapshot.json")
        val chosen = FileChooser.chooseFile(descriptor, project, null) ?: return

        ApplicationManager.getApplication().executeOnPooledThread {
            val binary = LuaLspBinaryLocator.findServerBinary()
            if (binary == null || !LuaLspBinaryLocator.supportsExtensionSubcommands(binary)) {
                ApplicationManager.getApplication().invokeLater {
                    Messages.showWarningDialog(
                        project,
                        "emmy_luals binary not found or does not support merge-snapshot.",
                        "EmmyLua Runtime Snapshot"
                    )
                }
                return@executeOnPooledThread
            }
            try {
                val cmd = GeneralCommandLine(
                    binary.toString(),
                    "merge-snapshot",
                    basePath,
                    chosen.path
                ).withCharset(StandardCharsets.UTF_8)
                val out = CapturingProcessHandler(cmd).runProcess(15_000)
                if (out.exitCode == 0) {
                    LuaWorkspaceSyncService.getInstance(project).syncMetadataAsync(
                        restartLspOnChange = true,
                        notifyUser = true
                    )
                } else {
                    notifyError(project, "Failed to merge snapshot: ${out.stderr}")
                }
            } catch (t: Throwable) {
                notifyError(project, "Failed to merge snapshot: ${t.message}")
            }
        }
    }

    private fun notifyError(project: com.intellij.openapi.project.Project, msg: String) {
        NotificationGroupManager.getInstance()
            .getNotificationGroup("EmmyLua.LSP")
            ?.createNotification("EmmyLua Runtime Snapshot", msg, NotificationType.WARNING)
            ?.notify(project)
    }
}

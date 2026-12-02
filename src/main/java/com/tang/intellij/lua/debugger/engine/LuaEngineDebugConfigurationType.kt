/*
 * Copyright (c) 2026. EmmyLua contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package com.tang.intellij.lua.debugger.engine

import com.intellij.execution.Executor
import com.intellij.execution.configurations.ConfigurationFactory
import com.intellij.execution.configurations.ConfigurationType
import com.intellij.execution.configurations.RunConfiguration
import com.intellij.execution.configurations.RunProfile
import com.intellij.execution.configurations.RunProfileState
import com.intellij.execution.executors.DefaultDebugExecutor
import com.intellij.execution.runners.ExecutionEnvironment
import com.intellij.execution.runners.RunConfigurationWithSuppressedDefaultRunAction
import com.intellij.execution.ui.RunContentDescriptor
import com.intellij.openapi.module.Module
import com.intellij.openapi.options.SettingsEditor
import com.intellij.openapi.project.Project
import com.intellij.openapi.util.JDOMExternalizerUtil
import com.intellij.ui.components.JBLabel
import com.intellij.util.ui.FormBuilder
import com.intellij.util.ui.UIUtil
import com.intellij.xdebugger.XDebugProcess
import com.intellij.xdebugger.XDebugProcessStarter
import com.intellij.xdebugger.XDebugSession
import com.intellij.xdebugger.XDebuggerManager
import com.tang.intellij.lua.debugger.LuaCommandLineState
import com.tang.intellij.lua.debugger.LuaConfigurationFactory
import com.tang.intellij.lua.debugger.LuaRunConfiguration
import com.tang.intellij.lua.debugger.LuaRunner
import com.tang.intellij.lua.debugger.emmy.EmmyDebugProcessBase
import com.tang.intellij.lua.debugger.emmy.SocketServerTransporter
import com.tang.intellij.lua.lang.LuaIcons
import org.jdom.Element
import java.awt.BorderLayout
import javax.swing.Icon
import javax.swing.JComponent
import javax.swing.JPanel
import javax.swing.JSpinner
import javax.swing.SpinnerNumberModel

class LuaEngineDebugConfigurationType : ConfigurationType {
    override fun getIcon(): Icon = LuaIcons.FILE

    override fun getConfigurationTypeDescription(): String =
        "Attach to Unity / xLua (luadbg) engine debugger"

    override fun getId(): String = "lua.engine.debugger"

    override fun getDisplayName(): String = "Lua Engine Debugger"

    override fun getConfigurationFactories(): Array<ConfigurationFactory> =
        arrayOf(LuaEngineDebugConfigurationFactory(this))
}

class LuaEngineDebugConfigurationFactory(type: LuaEngineDebugConfigurationType) : LuaConfigurationFactory(type) {
    override fun createTemplateConfiguration(project: Project): RunConfiguration {
        return LuaEngineDebugConfiguration(project, this)
    }
}

class LuaEngineDebugConfiguration(
    project: Project,
    factory: LuaEngineDebugConfigurationFactory
) : LuaRunConfiguration(project, factory), RunConfigurationWithSuppressedDefaultRunAction {

    companion object {
        const val HOST = "127.0.0.1"
        const val DEFAULT_PORT = 9966
    }

    var port: Int = DEFAULT_PORT

    override fun getConfigurationEditor(): SettingsEditor<out RunConfiguration> {
        return LuaEngineDebugSettingsEditor()
    }

    override fun getState(executor: Executor, environment: ExecutionEnvironment): RunProfileState {
        return LuaCommandLineState(environment)
    }

    override fun getValidModules(): Collection<Module> = emptyList()

    override fun writeExternal(element: Element) {
        super.writeExternal(element)
        JDOMExternalizerUtil.writeField(element, "PORT", port.toString())
    }

    override fun readExternal(element: Element) {
        super.readExternal(element)
        JDOMExternalizerUtil.readField(element, "PORT")?.toIntOrNull()?.let {
            port = it.coerceIn(1, 65535)
        }
    }
}

class LuaEngineDebugSettingsEditor : SettingsEditor<LuaEngineDebugConfiguration>() {
    private val portSpinner = JSpinner(
        SpinnerNumberModel(LuaEngineDebugConfiguration.DEFAULT_PORT, 1, 65535, 1)
    ).apply {
        editor = JSpinner.NumberEditor(this, "#")
    }

    override fun resetEditorFrom(s: LuaEngineDebugConfiguration) {
        portSpinner.value = s.port.coerceIn(1, 65535)
    }

    override fun applyEditorTo(s: LuaEngineDebugConfiguration) {
        s.port = (portSpinner.value as? Number)?.toInt()?.coerceIn(1, 65535)
            ?: LuaEngineDebugConfiguration.DEFAULT_PORT
    }

    override fun createEditor(): JComponent {
        val hint = JBLabel(
            "Listens on ${LuaEngineDebugConfiguration.HOST} and stays active across Unity Play Mode restarts.",
            UIUtil.ComponentStyle.SMALL,
            UIUtil.FontColor.BRIGHTER
        )
        val form = FormBuilder.createFormBuilder()
            .addLabeledComponent("Port:", portSpinner)
            .addComponent(hint)
            .addComponentFillVertically(JPanel(), 0)
            .panel
        return JPanel(BorderLayout()).apply {
            add(form, BorderLayout.NORTH)
        }
    }
}

class LuaEngineDebuggerRunner : LuaRunner() {
    companion object {
        const val ID = "lua.engine.runner"
    }

    override fun getRunnerId(): String = ID

    override fun canRun(executorId: String, runProfile: RunProfile): Boolean {
        return DefaultDebugExecutor.EXECUTOR_ID == executorId && runProfile is LuaEngineDebugConfiguration
    }

    override fun doExecute(state: RunProfileState, environment: ExecutionEnvironment): RunContentDescriptor {
        val manager = XDebuggerManager.getInstance(environment.project)
        val session = manager.startSession(environment, object : XDebugProcessStarter() {
            override fun start(session: XDebugSession): XDebugProcess {
                return LuaEngineDebugProcess(session)
            }
        })
        return session.runContentDescriptor
    }
}

class LuaEngineDebugProcess(session: XDebugSession) : EmmyDebugProcessBase(session) {
    private val configuration = session.runProfile as LuaEngineDebugConfiguration

    override val keepListeningOnDisconnect: Boolean
        get() = true

    override fun setupTransporter() {
        val server = SocketServerTransporter(
            LuaEngineDebugConfiguration.HOST,
            configuration.port,
            keepListening = true
        )
        server.handler = this
        server.logger = this
        this.transporter = server
        try {
            server.start()
        } catch (e: Exception) {
            error(e.localizedMessage ?: e.toString())
            stop()
            session.stop()
        }
    }
}

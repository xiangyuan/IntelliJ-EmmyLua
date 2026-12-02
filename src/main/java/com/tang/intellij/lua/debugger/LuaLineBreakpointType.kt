/*
 * Copyright (c) 2017. tangzx(love.tangzx@qq.com)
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

package com.tang.intellij.lua.debugger

import com.intellij.openapi.project.Project
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.ui.components.JBLabel
import com.intellij.ui.components.JBTextField
import com.intellij.util.xmlb.XmlSerializerUtil
import com.intellij.util.xmlb.annotations.Attribute
import com.intellij.xdebugger.breakpoints.XBreakpointProperties
import com.intellij.xdebugger.breakpoints.XLineBreakpoint
import com.intellij.xdebugger.breakpoints.XLineBreakpointType
import com.intellij.xdebugger.breakpoints.ui.XBreakpointCustomPropertiesPanel
import com.intellij.xdebugger.evaluation.XDebuggerEditorsProvider
import com.tang.intellij.lua.lang.LuaFileType
import java.awt.BorderLayout
import javax.swing.JComponent
import javax.swing.JPanel

class LuaLineBreakpointProperties : XBreakpointProperties<LuaLineBreakpointProperties>() {
    @Attribute("hitCondition")
    var hitCondition: String? = null

    override fun getState(): LuaLineBreakpointProperties = this

    override fun loadState(state: LuaLineBreakpointProperties) {
        XmlSerializerUtil.copyBean(state, this)
    }
}

/**
 *
 * Created by tangzx on 2016/12/30.
 */
class LuaLineBreakpointType : XLineBreakpointType<LuaLineBreakpointProperties>(ID, NAME) {
    private val editorsProvider = LuaDebuggerEditorsProvider()

    override fun getEditorsProvider(
        breakpoint: XLineBreakpoint<LuaLineBreakpointProperties>,
        project: Project
    ): XDebuggerEditorsProvider {
        return editorsProvider
    }

    override fun createBreakpointProperties(file: VirtualFile, line: Int): LuaLineBreakpointProperties {
        return LuaLineBreakpointProperties()
    }

    override fun createCustomPropertiesPanel(
        project: Project
    ): XBreakpointCustomPropertiesPanel<XLineBreakpoint<LuaLineBreakpointProperties>> {
        return object : XBreakpointCustomPropertiesPanel<XLineBreakpoint<LuaLineBreakpointProperties>>() {
            private val hitConditionField = JBTextField().apply {
                emptyText.text = "e.g. 5, >= 3, % 10"
                toolTipText = "Break when hit count matches: N, == N, >= N, > N, <= N, < N, % N"
            }

            override fun getComponent(): JComponent {
                return JPanel(BorderLayout(8, 0)).apply {
                    add(JBLabel("Hit condition:"), BorderLayout.WEST)
                    add(hitConditionField, BorderLayout.CENTER)
                }
            }

            override fun saveTo(breakpoint: XLineBreakpoint<LuaLineBreakpointProperties>) {
                val value = hitConditionField.text.trim().ifEmpty { null }
                breakpoint.properties?.hitCondition = value
            }

            override fun loadFrom(breakpoint: XLineBreakpoint<LuaLineBreakpointProperties>) {
                hitConditionField.text = breakpoint.properties?.hitCondition.orEmpty()
            }
        }
    }

    override fun canPutAt(file: VirtualFile, line: Int, project: Project): Boolean {
        return file.fileType === LuaFileType.INSTANCE
    }

    companion object {

        private const val ID = "lua-line"
        private const val NAME = "lua-line-breakpoint"
    }
}

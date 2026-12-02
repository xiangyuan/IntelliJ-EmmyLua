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

package com.tang.intellij.lua.debugger.emmy

import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.ui.ColoredTextContainer
import com.intellij.ui.SimpleTextAttributes
import com.intellij.xdebugger.XSourcePosition
import com.intellij.xdebugger.frame.XCompositeNode
import com.intellij.xdebugger.frame.XStackFrame
import com.intellij.xdebugger.frame.XValueChildrenList
import com.intellij.xdebugger.impl.XSourcePositionImpl
import com.tang.intellij.lua.debugger.emmy.value.LuaXValue
import com.tang.intellij.lua.psi.LuaFileManager
import com.tang.intellij.lua.psi.LuaFileUtil

class EmmyDebugStackFrame(val data: Stack, val process: EmmyDebugProcessBase) : XStackFrame() {
    private val values = XValueChildrenList()
    private var evaluator: EmmyEvaluator? = null
    private val sourcePosition by lazy {
        if (data.line <= 0) return@lazy null
        val file = resolveFile() ?: return@lazy null
        XSourcePositionImpl.create(file, data.line - 1)
    }

    private fun resolveFile(): VirtualFile? {
        val project = process.session.project
        val resolved = data.resolvedFile
        if (!resolved.isNullOrEmpty()) {
            LocalFileSystem.getInstance().findFileByPath(resolved)?.let { return it }
            LuaFileUtil.findFile(project, resolved)?.let { return it }
        }
        LuaFileUtil.findFile(project, data.file)?.let { return it }
        val raw = data.file.removePrefix("@")
        if (raw.isNotEmpty() && !raw.contains('/') && !raw.contains('\\') && raw.contains('.')) {
            val matchedExt = LuaFileManager.extensions
                .filter { it.isNotEmpty() }
                .sortedByDescending { it.length }
                .firstOrNull { raw.endsWith(it) }
            val stem = if (matchedExt != null) raw.substring(0, raw.length - matchedExt.length) else raw
            if (stem.contains('.')) {
                val slashPath = stem.replace('.', '/')
                LuaFileUtil.findFile(project, slashPath)?.let { return it }
            }
        }
        return null
    }

    init {
        data.localVariables.forEach {
            addValue(LuaXValue.create(it, this))
        }
        data.upvalueVariables.forEach {
            addValue(LuaXValue.create(it, this))
        }
    }

    override fun getEvaluator(): EmmyEvaluator? {
        if (evaluator == null)
            evaluator = EmmyEvaluator(this, process)
        return evaluator
    }

    override fun customizePresentation(component: ColoredTextContainer) {
        component.append("${data.file}:${data.functionName}:${data.line}", SimpleTextAttributes.REGULAR_ATTRIBUTES)
    }

    private fun addValue(node: LuaXValue) {
        values.add(node.name, node)
    }

    override fun computeChildren(node: XCompositeNode) {
        node.addChildren(values, true)
    }

    override fun getSourcePosition(): XSourcePosition? {
        return sourcePosition
    }
}
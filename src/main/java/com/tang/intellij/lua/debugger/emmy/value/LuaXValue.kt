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

package com.tang.intellij.lua.debugger.emmy.value

import com.intellij.icons.AllIcons
import com.intellij.xdebugger.XExpression
import com.intellij.xdebugger.evaluation.XDebuggerEvaluator
import com.intellij.xdebugger.frame.*
import com.tang.intellij.lua.debugger.LuaXBoolPresentation
import com.tang.intellij.lua.debugger.LuaXNumberPresentation
import com.tang.intellij.lua.debugger.LuaXStringPresentation
import com.tang.intellij.lua.debugger.emmy.EmmyDebugStackFrame
import com.tang.intellij.lua.debugger.emmy.LuaValueType
import com.tang.intellij.lua.debugger.emmy.SetValueReq
import com.tang.intellij.lua.debugger.emmy.VariableValue
import com.tang.intellij.lua.lang.LuaIcons
import java.util.*

abstract class LuaXValue(var value: VariableValue, val frame: EmmyDebugStackFrame) : XValue() {
    companion object {
        fun create(v: VariableValue, frame: EmmyDebugStackFrame): LuaXValue {
            return when(v.valueTypeValue) {
                LuaValueType.TSTRING -> StringXValue(v, frame)
                LuaValueType.TNUMBER -> NumberXValue(v, frame)
                LuaValueType.TBOOLEAN -> BoolXValue(v, frame)
                LuaValueType.TUSERDATA,
                LuaValueType.TTABLE -> TableXValue(v, frame)
                LuaValueType.GROUP -> GroupXValue(v, frame)
                else -> AnyXValue(v, frame)
            }
        }

        private fun isLuaIdentifier(name: String): Boolean {
            if (name.isEmpty()) return false
            val first = name[0]
            if (!(first == '_' || first in 'a'..'z' || first in 'A'..'Z')) return false
            return name.all { it == '_' || it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' }
        }

        private fun quoteLuaString(s: String): String {
            val sb = StringBuilder(s.length + 2)
            sb.append('"')
            for (ch in s) {
                when (ch) {
                    '\\' -> sb.append("\\\\")
                    '"' -> sb.append("\\\"")
                    '\n' -> sb.append("\\n")
                    '\r' -> sb.append("\\r")
                    '\t' -> sb.append("\\t")
                    else -> sb.append(ch)
                }
            }
            sb.append('"')
            return sb.toString()
        }
    }

    val name: String get() {
        return value.nameValue
    }

    var parent: LuaXValue? = null
    protected val children = mutableListOf<LuaXValue>()

    protected open fun onValueUpdated(newValue: VariableValue) {
        value = newValue
        children.clear()
        newValue.children?.sortedWith(VariableComparator)?.forEach {
            children.add(create(it, frame))
        }
    }

    protected fun renderValuePresentation(xValueNode: XValueNode) {
        when (value.valueTypeValue) {
            LuaValueType.TSTRING -> xValueNode.setPresentation(null, LuaXStringPresentation(value.value), false)
            LuaValueType.TNUMBER -> xValueNode.setPresentation(null, LuaXNumberPresentation(value.value), false)
            LuaValueType.TBOOLEAN -> xValueNode.setPresentation(null, LuaXBoolPresentation(value.value), false)
            LuaValueType.TUSERDATA,
            LuaValueType.TTABLE -> {
                val icon = when (value.valueTypeName) {
                    "C#" -> LuaIcons.CSHARP
                    "C++" -> LuaIcons.CPP
                    else -> AllIcons.Json.Object
                }
                xValueNode.setPresentation(icon, value.valueTypeName, value.value, true)
            }
            LuaValueType.GROUP -> xValueNode.setPresentation(AllIcons.Nodes.UpLevel, value.valueTypeName, value.value, true)
            else -> xValueNode.setPresentation(null, value.valueTypeName, value.value, false)
        }
    }

    protected fun buildEvalExpr(): String {
        var curName = name
        val properties = ArrayList<String>()
        var p = this.parent
        while (p != null) {
            if (!p.value.fake) {
                properties.add(curName)
                curName = p.name
            }
            p = p.parent
        }

        val sb = StringBuilder(curName)
        for (i in properties.indices.reversed()) {
            val parentName = properties[i]
            if (parentName.startsWith("["))
                sb.append(parentName)
            else
                sb.append(String.format("[\"%s\"]", parentName))
        }
        return sb.toString()
    }

    override fun computeChildren(node: XCompositeNode) {
        val kind = value.valueTypeValue
        if (kind != LuaValueType.TTABLE && kind != LuaValueType.TUSERDATA) {
            super.computeChildren(node)
            return
        }
        val ev = this.frame.evaluator
        if (ev != null) {
            ev.eval(buildEvalExpr(), value.cacheId, object : XDebuggerEvaluator.XEvaluationCallback {
                override fun errorOccurred(err: String) {
                    node.setErrorMessage(err)
                }

                override fun evaluated(evaluatedValue: XValue) {
                    if (evaluatedValue is LuaXValue &&
                        (evaluatedValue.value.valueTypeValue == LuaValueType.TTABLE ||
                            evaluatedValue.value.valueTypeValue == LuaValueType.TUSERDATA)
                    ) {
                        val cl = XValueChildrenList()
                        children.clear()
                        children.addAll(evaluatedValue.children)
                        children.forEach {
                            it.parent = this@LuaXValue
                            cl.add(it.name, it)
                        }
                        node.addChildren(cl, true)
                    } else {
                        node.setErrorMessage("nil")
                    }
                }
            }, 2)
        } else {
            super.computeChildren(node)
        }
    }

    private fun resolveEditableCacheId(): Int? {
        if (!frame.process.supportsSetValue || value.fake) return null
        val p = parent
        if (p == null) {
            return if (isLuaIdentifier(value.name)) 0 else null
        }
        val parentVal = p.value
        if (parentVal.valueTypeValue != LuaValueType.TTABLE || parentVal.cacheId <= 0) return null
        if (parentVal.valueTypeName == "C#" || parentVal.valueTypeName == "C++") return null
        if (value.name == "[metatable]") return null
        return when (value.nameTypeValue) {
            LuaValueType.TSTRING,
            LuaValueType.TNUMBER,
            LuaValueType.TBOOLEAN -> parentVal.cacheId
            else -> null
        }
    }

    override fun getModifier(): XValueModifier? {
        val targetCacheId = resolveEditableCacheId() ?: return null
        return object : XValueModifier() {
            override fun getInitialValueEditorText(): String {
                return when (value.valueTypeValue) {
                    LuaValueType.TSTRING -> quoteLuaString(value.value)
                    LuaValueType.TNUMBER,
                    LuaValueType.TBOOLEAN,
                    LuaValueType.TNIL -> value.value
                    else -> ""
                }
            }

            override fun setValue(expression: XExpression, callback: XModificationCallback) {
                val req = SetValueReq(
                    stackLevel = frame.data.level,
                    cacheId = targetCacheId,
                    name = value.name,
                    nameType = value.nameType,
                    value = expression.expression
                )
                frame.process.setValue(req) { rsp ->
                    if (rsp.success) {
                        rsp.value?.let { onValueUpdated(it) }
                        callback.valueModified()
                    } else {
                        callback.errorOccurred(rsp.error ?: "Failed to set value")
                    }
                }
            }
        }
    }
}

private object VariableComparator : Comparator<VariableValue> {
    override fun compare(o1: VariableValue, o2: VariableValue): Int {
        val w1 = if (o1.fake) 0 else 1
        val w2 = if (o2.fake) 0 else 1
        if (w1 != w2)
            return w1.compareTo(w2)
        return o1.nameValue.compareTo(o2.nameValue)
    }
}

class StringXValue(v: VariableValue, frame: EmmyDebugStackFrame) : LuaXValue(v, frame) {
    override fun computePresentation(xValueNode: XValueNode, place: XValuePlace) {
        renderValuePresentation(xValueNode)
    }
}

class NumberXValue(v: VariableValue, frame: EmmyDebugStackFrame) : LuaXValue(v, frame) {
    override fun computePresentation(xValueNode: XValueNode, place: XValuePlace) {
        renderValuePresentation(xValueNode)
    }
}

class BoolXValue(v: VariableValue, frame: EmmyDebugStackFrame) : LuaXValue(v, frame) {
    override fun computePresentation(xValueNode: XValueNode, place: XValuePlace) {
        renderValuePresentation(xValueNode)
    }
}

class AnyXValue(v: VariableValue, frame: EmmyDebugStackFrame) : LuaXValue(v, frame) {
    override fun computePresentation(xValueNode: XValueNode, place: XValuePlace) {
        renderValuePresentation(xValueNode)
    }
}

class GroupXValue(v: VariableValue, frame: EmmyDebugStackFrame) : LuaXValue(v, frame) {
    init {
        value.children?.
                sortedWith(VariableComparator)?.
                forEach {
                    children.add(create(it, frame))
                }
    }

    override fun computePresentation(xValueNode: XValueNode, place: XValuePlace) {
        renderValuePresentation(xValueNode)
    }

    override fun computeChildren(node: XCompositeNode) {
        val cl = XValueChildrenList()
        children.forEach {
            it.parent = this
            cl.add(it.name, it)
        }
        node.addChildren(cl, true)
    }
}

class TableXValue(v: VariableValue, frame: EmmyDebugStackFrame) : LuaXValue(v, frame) {
    init {
        value.children?.
                sortedWith(VariableComparator)?.
                forEach {
            children.add(create(it, frame))
        }
    }

    override fun computePresentation(xValueNode: XValueNode, place: XValuePlace) {
        renderValuePresentation(xValueNode)
    }
}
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

import com.google.gson.Gson
import com.intellij.execution.ui.ConsoleViewContentType
import com.intellij.openapi.application.ApplicationManager
import com.intellij.xdebugger.XDebugSession
import com.intellij.xdebugger.XDebuggerManager
import com.intellij.xdebugger.XSourcePosition
import com.intellij.xdebugger.breakpoints.XLineBreakpoint
import com.intellij.xdebugger.evaluation.XDebuggerEditorsProvider
import com.intellij.xdebugger.frame.XSuspendContext
import com.tang.intellij.lua.debugger.*
import com.tang.intellij.lua.psi.LuaFileManager
import com.tang.intellij.lua.psi.LuaFileUtil
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList

abstract class EmmyDebugProcessBase(session: XDebugSession) : LuaDebugProcess(session), ITransportHandler {
    private val editorsProvider = LuaDebuggerEditorsProvider()
    private val evalHandlers = CopyOnWriteArrayList<IEvalResultHandler>()
    private val setValueCallbacks = ConcurrentHashMap<Int, (SetValueRsp) -> Unit>()
    private val breakpoints = ConcurrentHashMap<Pair<String, Int>, BreakPoint>()
    @Volatile
    private var connected = false
    @Volatile
    var supportsSetValue = false
        private set
    protected var transporter: Transporter? = null

    protected open val keepListeningOnDisconnect: Boolean
        get() = false

    override fun sessionInitialized() {
        super.sessionInitialized()
        ApplicationManager.getApplication().executeOnPooledThread {
            setupTransporter()
        }
    }

    protected abstract fun setupTransporter()

    private fun createBreakPoint(sourcePosition: XSourcePosition, breakpoint: XLineBreakpoint<*>): BreakPoint? {
        val shortPath = sourcePosition.file.canonicalPath ?: return null
        val line = breakpoint.line + 1
        val hitCondition = (breakpoint.properties as? LuaLineBreakpointProperties)
            ?.hitCondition
            ?.trim()
            ?.ifEmpty { null }
        return if (breakpoint.isLogMessage) {
            BreakPoint(shortPath, line, null, breakpoint.logExpressionObject?.expression, hitCondition)
        } else {
            BreakPoint(shortPath, line, breakpoint.conditionExpression?.expression, null, hitCondition)
        }
    }

    private fun sameBreakPoint(a: BreakPoint?, b: BreakPoint): Boolean {
        return a != null &&
            a.file == b.file &&
            a.line == b.line &&
            a.condition == b.condition &&
            a.logMessage == b.logMessage &&
            a.hitCondition == b.hitCondition
    }

    private fun failPendingSetValues(reason: String) {
        val entries = setValueCallbacks.entries.toList()
        setValueCallbacks.clear()
        for ((seq, cb) in entries) {
            cb(SetValueRsp(seq, false, reason, null))
        }
    }

    private fun sendInitReq() {
        // send init
        val path = LuaFileUtil.getPluginVirtualFile("debugger/emmy/emmyHelper.lua")
        val code = if (path != null) File(path).readText() else ""
        val extList = LuaFileManager.extensions
        transporter?.send(InitMessage(code, extList))

        // sync and send all enabled bps once
        breakpoints.clear()
        val xBreakpoints = XDebuggerManager.getInstance(session.project)
            .breakpointManager
            .getBreakpoints(LuaLineBreakpointType::class.java)
        val toSend = mutableListOf<BreakPoint>()
        xBreakpoints.forEach { breakpoint ->
            if (!breakpoint.isEnabled) return@forEach
            val position = breakpoint.sourcePosition ?: return@forEach
            val bp = createBreakPoint(position, breakpoint) ?: return@forEach
            breakpoints[bp.file to bp.line] = bp
            toSend.add(bp)
        }
        if (toSend.isNotEmpty()) {
            transporter?.send(AddBreakPointReq(toSend))
        }

        // send ready
        transporter?.send(Message(MessageCMD.ReadyReq))
    }

    override fun onConnect(suc: Boolean) {
        if (suc) {
            connected = true
            ApplicationManager.getApplication().runReadAction {
                sendInitReq()
            }
        } else {
            stop()
        }
    }

    override fun onDisconnect() {
        connected = false
        supportsSetValue = false
        evalHandlers.clear()
        failPendingSetValues("Debugger disconnected")
        if (keepListeningOnDisconnect) {
            ApplicationManager.getApplication().invokeLater {
                if (session.isSuspended) {
                    session.resume()
                }
            }
        } else {
            stop()
            session.stop()
        }
    }

    override fun onReceiveMessage(cmd: MessageCMD, json: String) {
        when (cmd) {
            MessageCMD.InitRsp -> {
                val rsp = Gson().fromJson(json, InitRsp::class.java)
                supportsSetValue = rsp.capabilities?.contains("setValue") == true
                val engine = rsp.engine ?: "lua"
                val version = rsp.version?.takeIf { it.isNotEmpty() }?.let { " $it" } ?: ""
                val luaVersion = rsp.luaVersion?.takeIf { it.isNotEmpty() }?.let { ", $it" } ?: ""
                println("Debugger ready ($engine$version$luaVersion).", LogConsoleType.NORMAL, ConsoleViewContentType.SYSTEM_OUTPUT)
            }

            MessageCMD.BreakNotify -> {
                val data = Gson().fromJson(json, BreakNotify::class.java)
                onBreak(data)
            }

            MessageCMD.EvalRsp -> {
                val rsp = Gson().fromJson(json, EvalRsp::class.java)
                onEvalRsp(rsp)
            }

            MessageCMD.SetValueRsp -> {
                val rsp = Gson().fromJson(json, SetValueRsp::class.java)
                setValueCallbacks.remove(rsp.seq)?.invoke(rsp)
            }

            MessageCMD.LogNotify -> {
                val notify = Gson().fromJson(json, LogNotify::class.java)
                println(notify.message, LogConsoleType.NORMAL, ConsoleViewContentType.SYSTEM_OUTPUT)
            }

            else -> {
                println("Unknown message: $cmd")
            }
        }
    }

    override fun registerBreakpoint(sourcePosition: XSourcePosition, breakpoint: XLineBreakpoint<*>) {
        val bp = createBreakPoint(sourcePosition, breakpoint) ?: return
        val key = bp.file to bp.line
        val prev = breakpoints.put(key, bp)
        if (connected && !sameBreakPoint(prev, bp)) {
            send(AddBreakPointReq(listOf(bp)))
        }
    }

    override fun unregisterBreakpoint(sourcePosition: XSourcePosition, breakpoint: XLineBreakpoint<*>) {
        val shortPath = sourcePosition.file.canonicalPath ?: return
        val line = breakpoint.line + 1
        val removed = breakpoints.remove(shortPath to line)
        if (connected && removed != null) {
            send(RemoveBreakPointReq(listOf(removed)))
        }
    }

    override fun startPausing() {
        send(DebugActionMessage(DebugAction.Break))
    }

    override fun runToPosition(position: XSourcePosition, context: XSuspendContext?) {
        send(AddBreakPointReq(listOf(BreakPoint(position.file.path, position.line + 1, null, null, null))))
    }

    private fun onBreak(data: BreakNotify) {
        evalHandlers.clear()
        failPendingSetValues("Execution state changed")
        val frames = data.stacks.map { EmmyDebugStackFrame(it, this) }
        val top = frames.firstOrNull { it.sourcePosition != null }
            ?: frames.firstOrNull { it.data.line > 0 }
            ?: frames.firstOrNull()
        val stack = LuaExecutionStack(frames)
        if (top != null)
            stack.setTopFrame(top)
        val breakpoint = top?.sourcePosition?.let { getBreakpoint(it.file, it.line) }
        if (breakpoint != null) {
            ApplicationManager.getApplication().invokeLater {
                session.breakpointReached(breakpoint, null, LuaSuspendContext(stack))
                session.showExecutionPoint()
            }
        } else {
            ApplicationManager.getApplication().invokeLater {
                // todo: fix "Internal classes usages" & "Internal methods usages" problem
                /*val se = session
                if (se is XDebugSessionImpl)
                    se.positionReached(LuaSuspendContext(stack), true)
                else
                    se.positionReached(LuaSuspendContext(stack))*/
                session.positionReached(LuaSuspendContext(stack))
                session.showExecutionPoint()
            }
        }
    }

    private fun onEvalRsp(rsp: EvalRsp) {
        evalHandlers.forEach { it.handleMessage(rsp) }
    }

    override fun run() {
        send(DebugActionMessage(DebugAction.Continue))
    }

    override fun stop() {
        val wasConnected = connected
        connected = false
        supportsSetValue = false
        failPendingSetValues("Debug session stopped")
        if (wasConnected) {
            send(DebugActionMessage(DebugAction.Stop))
        }
        send(StopSign())
        transporter?.close()
        transporter = null
    }

    override fun startStepOver(context: XSuspendContext?) {
        send(DebugActionMessage(DebugAction.StepOver))
    }

    override fun startStepInto(context: XSuspendContext?) {
        send(DebugActionMessage(DebugAction.StepIn))
    }

    override fun startStepOut(context: XSuspendContext?) {
        send(DebugActionMessage(DebugAction.StepOut))
    }

    override fun getEditorsProvider(): XDebuggerEditorsProvider {
        return editorsProvider
    }

    fun addEvalResultHandler(handler: IEvalResultHandler) {
        evalHandlers.add(handler)
    }

    fun removeMessageHandler(handler: IEvalResultHandler) {
        evalHandlers.remove(handler)
    }

    fun setValue(req: SetValueReq, callback: (SetValueRsp) -> Unit) {
        if (!connected) {
            callback(SetValueRsp(req.seq, false, "Debugger is not connected", null))
            return
        }
        setValueCallbacks[req.seq] = callback
        send(req)
    }

    fun send(msg: IMessage) {
        transporter?.send(msg)
    }
}
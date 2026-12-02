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

import com.intellij.execution.ui.ConsoleViewContentType
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.util.SystemInfoRt
import com.tang.intellij.lua.debugger.DebugLogger
import com.tang.intellij.lua.debugger.LogConsoleType
import org.scalasbt.ipcsocket.UnixDomainServerSocket
import org.scalasbt.ipcsocket.UnixDomainSocket
import org.scalasbt.ipcsocket.Win32NamedPipeServerSocket
import org.scalasbt.ipcsocket.Win32NamedPipeSocket
import java.io.*
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.net.StandardSocketOptions
import java.nio.ByteBuffer
import java.nio.channels.ServerSocketChannel
import java.nio.channels.SocketChannel
import java.util.concurrent.LinkedBlockingQueue

class StopSign : Message(MessageCMD.Unknown)

interface ITransportHandler {
    fun onReceiveMessage(cmd: MessageCMD, json: String)
    fun onDisconnect()
    fun onConnect(suc: Boolean)
}

abstract class Transporter {

    var handler: ITransportHandler? = null

    var logger: DebugLogger? = null

    @Volatile
    protected var messageQueue = LinkedBlockingQueue<IMessage>()

    @Volatile
    protected var stopped = false

    open fun start() {

    }

    open fun close() {
        stopped = true
    }

    fun send(msg: IMessage) {
        messageQueue.put(msg)
    }

    protected fun onConnect(suc: Boolean) {
        handler?.onConnect(suc)
        if (suc) {
            logger?.println("Connected.", LogConsoleType.NORMAL, ConsoleViewContentType.SYSTEM_OUTPUT)
        }
    }

    protected open fun onDisconnect() {
        logger?.println("Disconnected.", LogConsoleType.NORMAL, ConsoleViewContentType.SYSTEM_OUTPUT)
    }

    protected fun onReceiveMessage(type: MessageCMD, json: String) {
        try {
            handler?.onReceiveMessage(type, json)
        } catch (e: Exception) {
            println(e)
        }
    }
}

abstract class SocketChannelTransporter : Transporter() {

    @Volatile
    protected var socket: SocketChannel? = null

    protected fun run(freshQueue: Boolean = false) {
        if (freshQueue) {
            messageQueue = LinkedBlockingQueue()
        }
        val queue = messageQueue
        val channel = socket
        ApplicationManager.getApplication().executeOnPooledThread {
            doReceive(queue, channel)
        }
        ApplicationManager.getApplication().executeOnPooledThread {
            doSend(queue, channel)
        }
    }

    protected open fun getInputStream(): InputStream? {
        return socket?.socket()?.getInputStream()
    }

    protected open fun getInputStream(channel: SocketChannel?): InputStream? {
        return channel?.socket()?.getInputStream() ?: getInputStream()
    }

    protected open fun write(ba: ByteArray) {
        val ch = socket ?: return
        writeChannel(ch, ba)
    }

    protected open fun write(channel: SocketChannel?, ba: ByteArray) {
        if (channel != null) {
            writeChannel(channel, ba)
        } else {
            write(ba)
        }
    }

    private fun writeChannel(channel: SocketChannel, ba: ByteArray) {
        val buf = ByteBuffer.wrap(ba)
        while (buf.hasRemaining()) {
            channel.write(buf)
        }
    }

    private fun doReceive(queue: LinkedBlockingQueue<IMessage>, channel: SocketChannel?) {
        val iss = getInputStream(channel)
        if (iss == null) {
            queue.put(StopSign())
            return
        }
        val reader = BufferedReader(InputStreamReader(iss, "UTF-8"))
        try {
            while (true) {
                val cmdValue = reader.readLine() ?: break
                val cmd = cmdValue.toInt()
                val json = reader.readLine() ?: break
                val type = MessageCMD.values().find { it.ordinal == cmd }
                onReceiveMessage(type ?: MessageCMD.Unknown, json)
            }
        } catch (_: Exception) {
            // Peer closed or socket errored; handled in finally.
        } finally {
            try {
                channel?.close()
            } catch (_: Exception) {
            }
            if (channel == null || socket === channel) {
                onDisconnect()
            }
            queue.put(StopSign())
        }
        println(">>> stop receive")
    }

    private fun doSend(queue: LinkedBlockingQueue<IMessage>, channel: SocketChannel?) {
        while (true) {
            val msg = queue.take()
            if (msg is StopSign)
                break
            try {
                val json = msg.toJSON()
                write(channel, "${msg.cmd}\n$json\n".toByteArray(Charsets.UTF_8))
            } catch (e: IOException) {
                break
            }
        }
        println(">>> stop send")
    }

    override fun close() {
        super.close()
        messageQueue.put(StopSign())
        try {
            socket?.close()
        } catch (_: Exception) {
        }
        socket = null
    }

    override fun onDisconnect() {
        super.onDisconnect()
        socket = null
    }
}

class SocketClientTransporter(val host: String, val port: Int) : SocketChannelTransporter() {

    private var server: SocketChannel? = null

    override fun start() {
        logger?.println("Try connect $host:$port ...", LogConsoleType.NORMAL, ConsoleViewContentType.SYSTEM_OUTPUT)
        val server = SocketChannel.open()
        val address = InetAddress.getByName(host)
        var connected = false
        if (server.connect(InetSocketAddress(address, port))) {
            this.server = server
            this.socket = server
            run()
            connected = true
        }
        onConnect(connected)
    }

    override fun onDisconnect() {
        super.onDisconnect()
        handler?.onDisconnect()
    }
}

class SocketServerTransporter(
    val host: String,
    val port: Int,
    val keepListening: Boolean = false
) : SocketChannelTransporter() {
    private var server = ServerSocketChannel.open()

    override fun start() {
        server.setOption(StandardSocketOptions.SO_REUSEADDR, true)
        server.bind(InetSocketAddress(InetAddress.getByName(host), port))
        logger?.println("Server($host:$port) open successfully, wait for connection...", LogConsoleType.NORMAL, ConsoleViewContentType.SYSTEM_OUTPUT)
        ApplicationManager.getApplication().executeOnPooledThread {
            while (!stopped) {
                val channel = try {
                    server.accept()
                } catch (e: Exception) {
                    if (stopped) break
                    continue
                }
                if (socket != null) {
                    try {
                        channel.close()
                    } catch (e: Exception) {
                        e.printStackTrace()
                    }
                } else {
                    socket = channel
                    run(freshQueue = keepListening)
                    onConnect(true)
                }
            }
        }
    }

    override fun onDisconnect() {
        super.onDisconnect()
        if (keepListening && !stopped) {
            logger?.println("Waiting for next connection on $host:$port...", LogConsoleType.NORMAL, ConsoleViewContentType.SYSTEM_OUTPUT)
            handler?.onDisconnect()
        }
    }

    override fun close() {
        super.close()
        try {
            server.close()
        } catch (_: Exception) {
        }
    }
}

private fun getPipename(name: String): String {
    return if (SystemInfoRt.isWindows) {
        """\\.\pipe\emmylua-$name"""
    } else {
        val tmpdir = System.getProperty("java.io.tmpdir")
        "$tmpdir$name"
    }
}

class PipelineClientTransporter(val name: String) : SocketChannelTransporter() {
    private var pipe: Socket? = null

    override fun start() {
        pipe = if (SystemInfoRt.isWindows) {
            Win32NamedPipeSocket(getPipename(name))
        } else {
            UnixDomainSocket(getPipename(name))
        }
        logger?.println("Pipeline($name) connect successfully.", LogConsoleType.NORMAL, ConsoleViewContentType.SYSTEM_OUTPUT)
        run()
        onConnect(true)
    }

    override fun getInputStream(): InputStream? {
        return pipe?.getInputStream()
    }

    override fun write(ba: ByteArray) {
        pipe?.getOutputStream()?.write(ba)
    }

    override fun close() {
        super.close()
        pipe?.close()
    }

    override fun onDisconnect() {
        super.onDisconnect()
        handler?.onDisconnect()
    }
}

class PipelineServerTransporter(val name: String) : SocketChannelTransporter() {
    private var pipe: ServerSocket? = null
    private var client: Socket? = null

    override fun start() {
        val pipeName = getPipename(name)
        pipe = if (SystemInfoRt.isWindows) {
            Win32NamedPipeServerSocket(pipeName)
        } else {
            val f = File(pipeName)
            if (f.exists()) {
                f.delete()
            }
            UnixDomainServerSocket(pipeName)
        }
        logger?.println("Pipeline($name) open successfully, wait for connection...", LogConsoleType.NORMAL, ConsoleViewContentType.SYSTEM_OUTPUT)
        ApplicationManager.getApplication().executeOnPooledThread {
            try {
                client = pipe?.accept()
                run()
                onConnect(true)
            } catch (e: Exception) {
                println(e)
                logger?.println(e.message ?: "Unknown error.", LogConsoleType.NORMAL, ConsoleViewContentType.ERROR_OUTPUT)
            }
        }
    }

    override fun getInputStream(): InputStream? {
        return client?.getInputStream()
    }

    override fun write(ba: ByteArray) {
        client?.getOutputStream()?.write(ba)
    }

    override fun close() {
        super.close()
        client?.close()
        client = null
        pipe?.close()
        pipe = null
    }
}

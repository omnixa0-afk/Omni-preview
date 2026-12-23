package org.omni.android.core

import android.app.Service
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.IBinder
import android.os.Process
import android.os.RemoteException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.asExecutor

/** Runs only in :courier. No profile is opened here. */
class CourierService : Service() {
    private val binder = object : ICourier.Stub() {
        // The core keeps one listener per courier process. A restarted app process brings a new
        // token; the listener takes it and answers with the same port.
        @Synchronized
        override fun start(token: ByteArray): Int {
            try {
                check(android.os.Binder.getCallingUid() == Process.myUid())
                return NativeBridge.startCourier(token)
            } finally {
                token.fill(0)
            }
        }
    }

    override fun onBind(intent: Intent) = binder

    override fun onDestroy() {
        super.onDestroy()
        // Drop all outstanding web subscriptions and their worker threads at once.
        if (android.app.Application.getProcessName() == "$packageName:courier") Process.killProcess(Process.myPid())
    }
}

/** One binding per active internet session. All calls originate on Dispatchers.IO. */
internal class CourierBinding(private val app: Context) {
    private var current: Connection? = null

    private inner class Connection : ServiceConnection {
        val ready = CountDownLatch(1)
        @Volatile var port = 0

        override fun onServiceConnected(name: ComponentName, service: IBinder) {
            val token = NativeBridge.courierToken()
            val assigned = try {
                ICourier.Stub.asInterface(service).start(token)
            } catch (_: RemoteException) {
                0
            } catch (_: RuntimeException) {
                0
            } finally {
                token.fill(0)
            }
            synchronized(this@CourierBinding) {
                if (current === this && service.isBinderAlive) {
                    port = assigned
                    NativeBridge.courierPort(port)
                }
                ready.countDown()
            }
        }

        override fun onServiceDisconnected(name: ComponentName) {
            synchronized(this@CourierBinding) {
                if (current === this) {
                    port = 0
                    NativeBridge.courierPort(0)
                }
            }
        }
    }

    fun connect() {
        val connection = synchronized(this) {
            current ?: Connection().also {
                check(app.bindService(Intent(app, CourierService::class.java),
                    Context.BIND_AUTO_CREATE, Dispatchers.IO.asExecutor(), it))
                current = it
            }
        }
        check(connection.ready.await(8, TimeUnit.SECONDS) && connection.port > 0)
    }

    @Synchronized
    fun close() {
        val connection = current ?: return
        current = null
        NativeBridge.courierPort(0)
        app.unbindService(connection)
    }
}

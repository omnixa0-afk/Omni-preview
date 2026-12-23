package org.omni.android.core

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Handler
import android.os.HandlerThread
import android.os.ParcelFileDescriptor
import android.os.ProxyFileDescriptorCallback
import android.os.storage.StorageManager
import android.provider.OpenableColumns
import android.system.ErrnoException
import android.system.OsConstants
import java.io.FileNotFoundException
import java.io.IOException
import kotlinx.coroutines.runBlocking
import org.omni.android.OmniApplication

/**
 * A message's file for another app («Открыть», «Поделиться»): read from the core as it is asked for, so no
 * plain copy is written. Only the app the user picked may read, and only this file.
 */
class FilesProvider : ContentProvider() {
    private val reader by lazy { Handler(HandlerThread("omni-files").apply { start() }.looper) }

    override fun onCreate() = true

    override fun getType(uri: Uri) = uri.getQueryParameter(TYPE)

    override fun query(uri: Uri, fields: Array<String>?, where: String?, values: Array<String>?, sort: String?): Cursor {
        val columns = fields ?: arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
        return MatrixCursor(columns).apply {
            addRow(columns.map {
                when (it) {
                    OpenableColumns.DISPLAY_NAME -> uri.lastPathSegment
                    OpenableColumns.SIZE -> uri.getQueryParameter(SIZE)?.toLongOrNull()
                    else -> null
                }
            })
        }
    }

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        if (mode != "r") throw FileNotFoundException("read only")
        val app = checkNotNull(context).applicationContext as OmniApplication
        val file = runBlocking { app.core.openMedia(uri.pathSegments[0]) } ?: throw FileNotFoundException("not here")
        val storage = app.getSystemService(StorageManager::class.java)
        return storage.openProxyFileDescriptor(ParcelFileDescriptor.MODE_READ_ONLY, object : ProxyFileDescriptorCallback() {
            override fun onGetSize() = file.size

            override fun onRead(offset: Long, size: Int, data: ByteArray): Int {
                var at = 0
                try {
                    while (at < size) {
                        val count = file.read(offset + at, data, at, size - at)
                        if (count < 0) break
                        at += count
                    }
                } catch (_: IOException) {
                    throw ErrnoException("read", OsConstants.EIO)
                }
                return at
            }

            override fun onRelease() = file.close()
        }, reader)
    }

    override fun insert(uri: Uri, values: ContentValues?) = null
    override fun update(uri: Uri, values: ContentValues?, where: String?, args: Array<String>?) = 0
    override fun delete(uri: Uri, where: String?, args: Array<String>?) = 0

    companion object {
        private const val TYPE = "type"
        private const val SIZE = "size"

        fun uri(context: Context, message: String, file: Attachment): Uri = Uri.Builder().scheme("content")
            .authority("${context.packageName}.files").appendPath(message).appendPath(file.name)
            .appendQueryParameter(TYPE, mimeOf(file) ?: "application/octet-stream")
            .appendQueryParameter(SIZE, file.size.toString()).build()
    }
}

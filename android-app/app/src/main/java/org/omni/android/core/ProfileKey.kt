package org.omni.android.core

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import java.io.File
import java.security.KeyStore
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Rust needs a stable 32-byte key. Keep that key encrypted under a separate,
 * non-exportable Keystore key, outside the directory managed by Rust.
 * Called under the process-wide core lock, before opening any database.
 */
internal object ProfileKey {
    private const val STORE = "AndroidKeyStore"
    private const val ALIAS = "org.omni.android.profile-wrap.v1"
    private const val CIPHER = "AES/GCM/NoPadding"
    private const val IV_SIZE = 12
    private const val KEY_SIZE = 32
    private const val TAG_SIZE = 16

    fun load(base: File, databaseDir: File): ByteArray {
        val store = KeyStore.getInstance(STORE).apply { load(null) }
        val envelope = AtomicFile(File(base, "omni-wrap-v1"))
        val storedKey = store.getKey(ALIAS, null) as SecretKey?
        if (!envelope.baseFile.exists()) {
            // Missing key material for an existing installation is never a first run.
            check(!databaseDir.exists())
            val key = storedKey ?: generate()
            val raw = ByteArray(KEY_SIZE)
            try {
                SecureRandom().nextBytes(raw)
                val cipher = Cipher.getInstance(CIPHER)
                cipher.init(Cipher.ENCRYPT_MODE, key)
                cipher.updateAAD(ALIAS.encodeToByteArray())
                val iv = cipher.iv
                check(iv.size == IV_SIZE)
                val sealed = iv + cipher.doFinal(raw)
                val stream = envelope.startWrite()
                try {
                    stream.write(sealed)
                    envelope.finishWrite(stream)
                } catch (e: Exception) {
                    envelope.failWrite(stream)
                    throw e
                }
            } finally {
                raw.fill(0)
            }
        }

        // Verify the persisted envelope even on first run. A locked or invalid
        // key, failed write, missing alias or damaged tag must stop startup.
        val key = checkNotNull(store.getKey(ALIAS, null) as SecretKey?)
        val sealed = envelope.readFully()
        check(sealed.size == IV_SIZE + KEY_SIZE + TAG_SIZE)
        val cipher = Cipher.getInstance(CIPHER)
        cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TAG_SIZE * 8, sealed, 0, IV_SIZE))
        cipher.updateAAD(ALIAS.encodeToByteArray())
        return cipher.doFinal(sealed, IV_SIZE, sealed.size - IV_SIZE)
    }

    private fun generate(): SecretKey {
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, STORE)
        val spec = KeyGenParameterSpec.Builder(
            ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        )
            .setKeySize(256)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .build()
        generator.init(spec)
        return generator.generateKey()
    }
}

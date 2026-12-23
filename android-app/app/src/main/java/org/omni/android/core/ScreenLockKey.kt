package org.omni.android.core

import android.app.KeyguardManager
import android.content.Context
import android.os.Build
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.security.keystore.UserNotAuthenticatedException
import android.util.AtomicFile
import java.io.File
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * The profile's password on Android (docs/decisions/android-profile-key-screen-lock.md): a random
 * secret sealed by a Keystore key that works only for a few seconds after the phone's screen lock was
 * confirmed. The core keeps the account root, the phrase and the working key under it; everything
 * that delivers messages stays under [ProfileKey], usable in the background.
 */
internal object ScreenLockKey {
    private const val STORE = "AndroidKeyStore"
    private const val ALIAS = "org.omni.android.screen-lock.v1"
    private const val CIPHER = "AES/GCM/NoPadding"
    private const val IV_SIZE = 12
    private const val SECRET_SIZE = 32
    private const val TAG_SIZE = 16
    /** How long the key works after the screen lock is confirmed. */
    private const val WINDOW_SECONDS = 10

    fun secure(context: Context) = context.getSystemService(KeyguardManager::class.java).isDeviceSecure

    private fun envelope(base: File) = AtomicFile(File(base, "omni-screen-lock-v1"))

    fun exists(base: File) = envelope(base).baseFile.exists()

    /** A new secret, sealed. Only right after the screen lock was confirmed. */
    fun create(base: File): String {
        forget(base)
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, STORE)
        val spec = KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setKeySize(256)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setUserAuthenticationRequired(true)
            .apply {
                if (Build.VERSION.SDK_INT >= 30) setUserAuthenticationParameters(
                    WINDOW_SECONDS, KeyProperties.AUTH_DEVICE_CREDENTIAL or KeyProperties.AUTH_BIOMETRIC_STRONG,
                ) else @Suppress("DEPRECATION") setUserAuthenticationValidityDurationSeconds(WINDOW_SECONDS)
            }
            .build()
        generator.init(spec)
        val key = generator.generateKey()
        val secret = ByteArray(SECRET_SIZE).also { SecureRandom().nextBytes(it) }
        try {
            val cipher = Cipher.getInstance(CIPHER)
            cipher.init(Cipher.ENCRYPT_MODE, key)
            cipher.updateAAD(ALIAS.encodeToByteArray())
            val sealed = cipher.iv + cipher.doFinal(secret)
            val file = envelope(base)
            val stream = file.startWrite()
            try {
                stream.write(sealed)
                file.finishWrite(stream)
            } catch (e: Exception) {
                file.failWrite(stream)
                throw e
            }
            return secret.toHex()
        } finally {
            secret.fill(0)
        }
    }

    /**
     * The secret, right after the screen lock was confirmed; null when it is gone for good (the screen
     * lock was removed or reset: Android destroys such keys; a damaged file) — the phrase then protects
     * the profile anew. The screen lock not confirmed in time is an error, not a loss.
     */
    fun read(base: File): String? {
        val file = envelope(base)
        if (!file.baseFile.exists()) return null
        val secret = try {
            val key = KeyStore.getInstance(STORE).apply { load(null) }.getKey(ALIAS, null) as SecretKey?
            val sealed = file.readFully()
            if (key == null || sealed.size != IV_SIZE + SECRET_SIZE + TAG_SIZE) null
            else Cipher.getInstance(CIPHER).run {
                init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TAG_SIZE * 8, sealed, 0, IV_SIZE))
                updateAAD(ALIAS.encodeToByteArray())
                doFinal(sealed, IV_SIZE, sealed.size - IV_SIZE)
            }
        } catch (e: UserNotAuthenticatedException) {
            throw e
        } catch (_: GeneralSecurityException) {
            null // KeyPermanentlyInvalidatedException, UnrecoverableKeyException, AEADBadTagException
        }
        if (secret == null) {
            forget(base)
            return null
        }
        try {
            return secret.toHex()
        } finally {
            secret.fill(0)
        }
    }

    fun forget(base: File) {
        envelope(base).delete()
        try {
            KeyStore.getInstance(STORE).apply { load(null) }.deleteEntry(ALIAS)
        } catch (_: Exception) {
        }
    }

    private fun ByteArray.toHex() = joinToString("") { "%02x".format(it) }
}

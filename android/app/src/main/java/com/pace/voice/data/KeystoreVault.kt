package com.pace.voice.data

import android.content.Context
import android.content.SharedPreferences
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import android.util.Base64
import kotlinx.serialization.Serializable
import kotlinx.serialization.decodeFromString
import kotlinx.serialization.encodeToString
import uniffi.pace_client_core.PairedHostInfo
import java.security.InvalidKeyException
import java.security.KeyStore
import java.security.KeyStoreException
import java.security.UnrecoverableKeyException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Serializable representation of a paired PACE host, mirroring UniFFI [PairedHostInfo].
 */
@Serializable
data class StoredPairedHost(
    val hostEndpointId: String,
    val deviceId: String,
    val hostName: String,
    val relayUrl: String? = null,
    val directAddrs: List<String> = emptyList(),
    val pairedAtMs: Long = 0L,
) {
    fun toFfi(): PairedHostInfo = PairedHostInfo(
        hostEndpointId = hostEndpointId,
        deviceId = deviceId,
        hostName = hostName,
        relayUrl = relayUrl,
        directAddrs = directAddrs,
        pairedAtMs = pairedAtMs,
    )

    companion object {
        fun fromFfi(info: PairedHostInfo): StoredPairedHost = StoredPairedHost(
            hostEndpointId = info.hostEndpointId,
            deviceId = info.deviceId,
            hostName = info.hostName,
            relayUrl = info.relayUrl,
            directAddrs = info.directAddrs,
            pairedAtMs = info.pairedAtMs,
        )
    }
}

/**
 * Secure persistence interface for the client identity secret key, paired host metadata,
 * and local audio preferences.
 */
interface PaceVault {
    fun loadOrCreateSecretKeyHex(generator: () -> String): String
    fun loadPairedHost(): StoredPairedHost?
    fun savePairedHost(host: StoredPairedHost)
    fun clearPairedHost()
    fun loadClientNsActive(): Boolean
    fun saveClientNsActive(active: Boolean)
}

/**
 * Android Keystore-backed [PaceVault] using AES-256-GCM (`AES/GCM/NoPadding`) with a
 * hardware-backed master key stored under alias `"pace_vault_master_key"` and ciphertexts
 * persisted in private [SharedPreferences] (`"pace_vault_prefs"`).
 */
class AndroidKeystoreVault(context: Context) : PaceVault {
    private val prefs: SharedPreferences =
        context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    private val lock = Any()

    override fun loadOrCreateSecretKeyHex(generator: () -> String): String = synchronized(lock) {
        val existing = decryptString(prefs.getString(PREF_SECRET_KEY, null))
        if (existing != null && isValidSecretKeyHex(existing)) {
            return@synchronized existing
        }

        val generated = generator().trim().lowercase()
        require(isValidSecretKeyHex(generated)) {
            "Generated client secret key must be 64 hexadecimal characters"
        }
        val encrypted = encryptString(generated)
        prefs.edit().putString(PREF_SECRET_KEY, encrypted).apply()
        generated
    }

    override fun loadPairedHost(): StoredPairedHost? = synchronized(lock) {
        val raw = prefs.getString(PREF_PAIRED_HOST, null) ?: return@synchronized null
        val json = decryptString(raw) ?: run {
            prefs.edit().remove(PREF_PAIRED_HOST).apply()
            return@synchronized null
        }
        runCatching { PaceJson.decodeFromString<StoredPairedHost>(json) }
            .onFailure { prefs.edit().remove(PREF_PAIRED_HOST).apply() }
            .getOrNull()
    }

    override fun savePairedHost(host: StoredPairedHost) = synchronized(lock) {
        val encoded = PaceJson.encodeToString(host)
        val encrypted = encryptString(encoded)
        prefs.edit().putString(PREF_PAIRED_HOST, encrypted).apply()
    }

    override fun clearPairedHost() = synchronized(lock) {
        prefs.edit().remove(PREF_PAIRED_HOST).apply()
    }

    override fun loadClientNsActive(): Boolean = synchronized(lock) {
        prefs.getBoolean(PREF_CLIENT_NS_ACTIVE, false)
    }

    override fun saveClientNsActive(active: Boolean) = synchronized(lock) {
        prefs.edit().putBoolean(PREF_CLIENT_NS_ACTIVE, active).apply()
    }

    private fun loadKeyStore(): KeyStore = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }

    private fun getOrCreateMasterKey(): SecretKey {
        val keyStore = loadKeyStore()
        val existing = try {
            keyStore.getKey(KEY_ALIAS, null) as? SecretKey
        } catch (_: UnrecoverableKeyException) {
            resetCorruptedVault(keyStore)
            null
        } catch (_: KeyPermanentlyInvalidatedException) {
            resetCorruptedVault(keyStore)
            null
        } catch (_: KeyStoreException) {
            resetCorruptedVault(keyStore)
            null
        }
        if (existing != null) {
            return existing
        }
        return createMasterKey()
    }

    private fun createMasterKey(): SecretKey {
        val keyGenerator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
        val spec = KeyGenParameterSpec.Builder(
            KEY_ALIAS,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(AES_KEY_BITS)
            .setRandomizedEncryptionRequired(true)
            .build()
        keyGenerator.init(spec)
        return keyGenerator.generateKey()
    }

    private fun resetCorruptedVault(keyStore: KeyStore) {
        runCatching {
            if (keyStore.containsAlias(KEY_ALIAS)) {
                keyStore.deleteEntry(KEY_ALIAS)
            }
        }
        prefs.edit()
            .remove(PREF_SECRET_KEY)
            .remove(PREF_PAIRED_HOST)
            .apply()
    }

    private fun encryptString(plaintext: String): String {
        val initAndEncrypt = { key: SecretKey ->
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.ENCRYPT_MODE, key)
            val iv = cipher.iv
            require(iv.size == GCM_IV_BYTES) {
                "Unexpected AES-GCM IV length: ${iv.size}"
            }
            val ciphertext = cipher.doFinal(plaintext.toByteArray(Charsets.UTF_8))
            val payload = ByteArray(GCM_IV_BYTES + ciphertext.size)
            System.arraycopy(iv, 0, payload, 0, GCM_IV_BYTES)
            System.arraycopy(ciphertext, 0, payload, GCM_IV_BYTES, ciphertext.size)
            Base64.encodeToString(payload, Base64.NO_WRAP)
        }
        return try {
            initAndEncrypt(getOrCreateMasterKey())
        } catch (e: Exception) {
            if (
                e is KeyPermanentlyInvalidatedException ||
                e is UnrecoverableKeyException ||
                e is InvalidKeyException ||
                e is KeyStoreException
            ) {
                resetCorruptedVault(loadKeyStore())
                initAndEncrypt(createMasterKey())
            } else {
                throw e
            }
        }
    }

    private fun decryptString(encoded: String?): String? {
        if (encoded.isNullOrBlank()) return null
        return runCatching {
            val payload = Base64.decode(encoded, Base64.NO_WRAP)
            if (payload.size < GCM_IV_BYTES + GCM_TAG_BYTES) return null
            val iv = payload.copyOfRange(0, GCM_IV_BYTES)
            val ciphertext = payload.copyOfRange(GCM_IV_BYTES, payload.size)
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, getOrCreateMasterKey(), GCMParameterSpec(GCM_TAG_BITS, iv))
            String(cipher.doFinal(ciphertext), Charsets.UTF_8)
        }.getOrNull()
    }

    companion object {
        const val PREFS_NAME = "pace_vault_prefs"
        const val KEY_ALIAS = "pace_vault_master_key"

        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val AES_KEY_BITS = 256
        private const val GCM_IV_BYTES = 12
        private const val GCM_TAG_BYTES = 16
        private const val GCM_TAG_BITS = 128

        private const val PREF_SECRET_KEY = "client_secret_key_enc"
        private const val PREF_PAIRED_HOST = "paired_host_enc"
        private const val PREF_CLIENT_NS_ACTIVE = "client_ns_active"

        internal fun isValidSecretKeyHex(value: String): Boolean {
            if (value.length != 64) return false
            return value.all { ch ->
                ch in '0'..'9' || ch in 'a'..'f' || ch in 'A'..'F'
            }
        }
    }
}

/**
 * Pure JVM in-memory [PaceVault] implementation for unit tests and Compose previews.
 */
class InMemoryPaceVault(
    private var secretKeyHex: String? = null,
    private var pairedHost: StoredPairedHost? = null,
    private var clientNsActive: Boolean = false,
) : PaceVault {
    override fun loadOrCreateSecretKeyHex(generator: () -> String): String {
        val current = secretKeyHex
        if (current != null && AndroidKeystoreVault.isValidSecretKeyHex(current)) {
            return current
        }
        val created = generator().trim().lowercase()
        secretKeyHex = created
        return created
    }

    override fun loadPairedHost(): StoredPairedHost? = pairedHost

    override fun savePairedHost(host: StoredPairedHost) {
        pairedHost = host
    }

    override fun clearPairedHost() {
        pairedHost = null
    }

    override fun loadClientNsActive(): Boolean = clientNsActive

    override fun saveClientNsActive(active: Boolean) {
        clientNsActive = active
    }
}

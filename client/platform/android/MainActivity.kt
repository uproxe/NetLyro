// NetLyro для Android: ключ базы в Android Keystore и открытие принятых файлов.
// Сервисы Google не используются.

package io.github.uproxe.netlyro

import android.content.Context
import android.content.Intent
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import androidx.core.content.FileProvider
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodChannel
import java.io.File
import java.security.KeyStore
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

class MainActivity : FlutterActivity() {
    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)
        MethodChannel(flutterEngine.dartExecutor.binaryMessenger, "netlyro/platform").setMethodCallHandler { call, result ->
            when (call.method) {
                "dbKey" -> try {
                    result.success(DbKey.get(applicationContext))
                } catch (e: Exception) {
                    result.error("keystore", e.message, null)
                }
                "openFile" -> try {
                    val path = call.argument<String>("path") ?: ""
                    val mime = call.argument<String>("mime") ?: "*/*"
                    val uri = FileProvider.getUriForFile(this, "$packageName.files", File(path))
                    val view = Intent(Intent.ACTION_VIEW)
                        .setDataAndType(uri, mime)
                        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
                    startActivity(Intent.createChooser(view, "Открыть").addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                    result.success(true)
                } catch (e: Exception) {
                    result.error("open", e.message, null)
                }
                else -> result.notImplemented()
            }
        }
    }
}

/// Ключ локальной базы (32 случайных байта), зашифрованный ключом из Android Keystore.
/// Сам ключ Keystore не покидает защищённое хранилище устройства.
object DbKey {
    private const val ALIAS = "netlyro-db"
    private const val PREF = "db_key"

    private fun secret(): SecretKey {
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (ks.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val gen = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        gen.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build()
        )
        return gen.generateKey()
    }

    fun get(ctx: Context): String {
        val prefs = ctx.getSharedPreferences("netlyro", Context.MODE_PRIVATE)
        val key = secret()
        val stored = prefs.getString(PREF, null)
        if (stored != null) {
            val raw = Base64.decode(stored, Base64.NO_WRAP)
            val c = Cipher.getInstance("AES/GCM/NoPadding")
            c.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, raw.copyOfRange(0, 12)))
            return Base64.encodeToString(c.doFinal(raw.copyOfRange(12, raw.size)), Base64.NO_WRAP)
        }
        val db = ByteArray(32).also { SecureRandom().nextBytes(it) }
        val c = Cipher.getInstance("AES/GCM/NoPadding")
        c.init(Cipher.ENCRYPT_MODE, key)
        val sealed = c.iv + c.doFinal(db)
        prefs.edit().putString(PREF, Base64.encodeToString(sealed, Base64.NO_WRAP)).commit()
        return Base64.encodeToString(db, Base64.NO_WRAP)
    }
}

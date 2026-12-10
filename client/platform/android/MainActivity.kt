// NetLyro для Android: ключ базы в Android Keystore, папка и открытие принятых файлов, фоновая служба,
// звонки (уведомление на весь экран, экран поверх блокировки), разрешения. Сервисы Google не используются.
//
// Движок Flutter живёт дольше экрана: его создаёт и держит FlutterHost (кэш движков), поэтому служба
// продолжает принимать сообщения и звонки, когда экран закрыт, а открытый заново экран
// подключается к уже работающему движку.

package io.github.uproxe.netlyro

import android.Manifest
import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.media.AudioAttributes
import android.media.AudioManager
import android.media.Ringtone
import android.media.RingtoneManager
import android.media.ToneGenerator
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.VibrationEffect
import android.os.Vibrator
import android.provider.Settings
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import android.util.Log
import android.view.WindowManager
import androidx.core.app.ActivityCompat
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.app.Person
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import io.flutter.FlutterInjector
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.embedding.engine.FlutterEngineCache
import io.flutter.embedding.engine.dart.DartExecutor
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import java.io.File
import java.lang.ref.WeakReference
import java.security.KeyStore
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

private const val TAG = "NetLyro"

class MainActivity : FlutterActivity() {
    override fun provideFlutterEngine(context: Context): FlutterEngine = FlutterHost.ensure(context)

    // Движок общий со службой — экран его не уничтожает.
    override fun shouldDestroyEngineWithHost(): Boolean = false

    override fun onCreate(savedInstanceState: Bundle?) {
        FlutterHost.activity = WeakReference(this)
        super.onCreate(savedInstanceState)
        handleIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleIntent(intent)
    }

    override fun onResume() {
        super.onResume()
        FlutterHost.activity = WeakReference(this)
    }

    override fun onDestroy() {
        if (FlutterHost.activity?.get() === this) FlutterHost.activity = null
        super.onDestroy()
    }

    private fun handleIntent(i: Intent?) {
        val id = i?.getStringExtra("call") ?: return
        when (i.action) {
            Calls.ACTION_ANSWER -> {
                Calls.screen(this, true, false)
                Sounds.stop()
                NotificationManagerCompat.from(this).cancel(Calls.NOTIF_INCOMING)
                FlutterHost.toDart("callAction", mapOf("action" to "answer", "id" to id))
            }
            Calls.ACTION_SHOW -> Calls.screen(this, true, false)
        }
    }

    @Deprecated("Deprecated in Java")
    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        val ok = grantResults.isNotEmpty() && grantResults.all { it == PackageManager.PERMISSION_GRANTED }
        FlutterHost.pendingPerm.remove(requestCode)?.success(ok)
    }
}

/// Движок Flutter, общий для экрана, службы и приёмников уведомлений.
object FlutterHost {
    private const val ENGINE = "netlyro"
    private const val CHANNEL = "netlyro/platform"
    var activity: WeakReference<MainActivity>? = null
    val pendingPerm = HashMap<Int, MethodChannel.Result>()
    private var nextPerm = 7000
    private var channel: MethodChannel? = null

    fun ensure(ctx: Context): FlutterEngine {
        FlutterEngineCache.getInstance().get(ENGINE)?.let { return it }
        val app = ctx.applicationContext
        val loader = FlutterInjector.instance().flutterLoader()
        loader.startInitialization(app)
        loader.ensureInitializationComplete(app, null)
        val engine = FlutterEngine(app)
        channel = MethodChannel(engine.dartExecutor.binaryMessenger, CHANNEL).also { ch ->
            ch.setMethodCallHandler { call, result -> Platform.handle(app, call, result) }
        }
        engine.dartExecutor.executeDartEntrypoint(DartExecutor.DartEntrypoint.createDefault())
        FlutterEngineCache.getInstance().put(ENGINE, engine)
        return engine
    }

    fun toDart(method: String, args: Map<String, Any?>) {
        Handler(Looper.getMainLooper()).post { channel?.invokeMethod(method, args) }
    }

    fun permCode(): Int = nextPerm++
}

/// Вызовы из Dart.
object Platform {
    private fun granted(ctx: Context, p: String) =
        ContextCompat.checkSelfPermission(ctx, p) == PackageManager.PERMISSION_GRANTED

    private fun notificationsOk(ctx: Context): Boolean =
        NotificationManagerCompat.from(ctx).areNotificationsEnabled() &&
            (Build.VERSION.SDK_INT < 33 || granted(ctx, Manifest.permission.POST_NOTIFICATIONS))

    private fun fullScreenOk(ctx: Context): Boolean =
        Build.VERSION.SDK_INT < 34 || ctx.getSystemService(NotificationManager::class.java).canUseFullScreenIntent()

    // Принятый файл — другому приложению: content://…, без доступа к самой папке.
    private fun fileUri(ctx: Context, path: String): Uri =
        FileProvider.getUriForFile(ctx, "${ctx.packageName}.files", File(path))

    @Suppress("DEPRECATION")
    private fun sharedDownloads(): String? =
        if (Build.VERSION.SDK_INT >= 30) {
            Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)?.absolutePath
        } else {
            null
        }

    private fun batteryOk(ctx: Context): Boolean =
        ctx.getSystemService(PowerManager::class.java).isIgnoringBatteryOptimizations(ctx.packageName)

    fun handle(ctx: Context, call: MethodCall, result: MethodChannel.Result) {
        try {
            when (call.method) {
                "dbKey" -> result.success(DbKey.get(ctx))
                // Общая папка «Загрузки»: с Android 11 приложение пишет туда свои файлы без разрешений, и их
                // открывают другие приложения и видят файловые менеджеры. На Android 10 и старше — null:
                // принятые файлы остаются в папке приложения (там она видна в файловых менеджерах).
                "downloadsDir" -> result.success(sharedDownloads())
                // Адрес принятого файла для других приложений (проверка в сквозном испытании).
                "fileUri" -> result.success(fileUri(ctx, call.argument<String>("path") ?: "").toString())
                "openFile" -> {
                    val path = call.argument<String>("path") ?: ""
                    val mime = call.argument<String>("mime") ?: "*/*"
                    val uri = fileUri(ctx, path)
                    val view = Intent(Intent.ACTION_VIEW)
                        .setDataAndType(uri, mime)
                        .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
                    ctx.startActivity(Intent.createChooser(view, "Открыть").addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                    result.success(true)
                }
                "serviceStart" -> {
                    ctx.getSharedPreferences("netlyro", Context.MODE_PRIVATE).edit().putBoolean("service", true).apply()
                    askNotificationsOnce(ctx)
                    NetLyroService.start(ctx)
                    result.success(true)
                }
                "serviceStop" -> {
                    ctx.getSharedPreferences("netlyro", Context.MODE_PRIVATE).edit().putBoolean("service", false).apply()
                    ctx.stopService(Intent(ctx, NetLyroService::class.java))
                    result.success(true)
                }
                // Добавление этого устройства: служба держит процесс, пока пользователь пересылает код в
                // другом приложении (без неё Android усыпляет свёрнутое приложение и рвёт связь с сервером).
                // Настройку «служба после входа» не трогает.
                "linkHold" -> {
                    if (call.argument<Boolean>("on") == true) {
                        NetLyroService.start(ctx)
                    } else if (!ctx.getSharedPreferences("netlyro", Context.MODE_PRIVATE).getBoolean("service", false)) {
                        ctx.stopService(Intent(ctx, NetLyroService::class.java))
                    }
                    result.success(true)
                }
                "sound" -> {
                    Sounds.play(ctx, call.argument<String>("op") ?: "stop")
                    result.success(true)
                }
                "callIncoming" -> {
                    Calls.incoming(ctx, call.argument<String>("id") ?: "", call.argument<String>("name") ?: "")
                    result.success(true)
                }
                "callOngoing" -> {
                    Calls.ongoing(ctx, call.argument<String>("id") ?: "", call.argument<String>("name") ?: "")
                    result.success(true)
                }
                "callEnded" -> {
                    Calls.ended(ctx, call.argument<String>("name") ?: "", call.argument<Boolean>("missed") ?: false)
                    result.success(true)
                }
                "messageNotify" -> {
                    Notes.message(ctx, call.argument<String>("chat") ?: "", call.argument<String>("name") ?: "")
                    result.success(true)
                }
                "callScreen" -> {
                    val a = FlutterHost.activity?.get()
                    if (a != null) Calls.screen(a, call.argument<Boolean>("on") ?: false, call.argument<Boolean>("proximity") ?: false)
                    result.success(true)
                }
                "requestPermission" -> {
                    val p = Manifest.permission.RECORD_AUDIO
                    val a = FlutterHost.activity?.get()
                    when {
                        granted(ctx, p) -> result.success(true)
                        a == null -> result.success(false)
                        else -> {
                            val code = FlutterHost.permCode()
                            FlutterHost.pendingPerm[code] = result
                            ActivityCompat.requestPermissions(a, arrayOf(p), code)
                        }
                    }
                }
                "permissions" -> result.success(
                    mapOf(
                        "notifications" to notificationsOk(ctx),
                        "full_screen" to fullScreenOk(ctx),
                        "battery" to batteryOk(ctx),
                    )
                )
                "fix" -> {
                    fix(ctx, call.argument<String>("what") ?: "")
                    result.success(true)
                }
                else -> result.notImplemented()
            }
        } catch (e: Exception) {
            Log.w(TAG, "${call.method}: $e")
            result.error(call.method, e.message, null)
        }
    }

    private fun askNotificationsOnce(ctx: Context) {
        if (Build.VERSION.SDK_INT < 33 || granted(ctx, Manifest.permission.POST_NOTIFICATIONS)) return
        val prefs = ctx.getSharedPreferences("netlyro", Context.MODE_PRIVATE)
        if (prefs.getBoolean("asked_notifications", false)) return
        val a = FlutterHost.activity?.get() ?: return
        prefs.edit().putBoolean("asked_notifications", true).apply()
        ActivityCompat.requestPermissions(a, arrayOf(Manifest.permission.POST_NOTIFICATIONS), FlutterHost.permCode())
    }

    @SuppressLint("BatteryLife")
    private fun fix(ctx: Context, what: String) {
        val pkg = Uri.parse("package:${ctx.packageName}")
        val a = FlutterHost.activity?.get()
        val intent = when (what) {
            "notifications" -> {
                if (Build.VERSION.SDK_INT >= 33 && a != null &&
                    !granted(ctx, Manifest.permission.POST_NOTIFICATIONS) &&
                    ActivityCompat.shouldShowRequestPermissionRationale(a, Manifest.permission.POST_NOTIFICATIONS)
                ) {
                    ActivityCompat.requestPermissions(a, arrayOf(Manifest.permission.POST_NOTIFICATIONS), FlutterHost.permCode())
                    return
                }
                Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, ctx.packageName)
            }
            "full_screen" -> if (Build.VERSION.SDK_INT >= 34) {
                Intent(Settings.ACTION_MANAGE_APP_USE_FULL_SCREEN_INTENT, pkg)
            } else {
                Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, pkg)
            }
            // Разрешение уже есть — открыть список «Оптимизация батареи»: там его можно вернуть (само приложение
            // снять исключение не может).
            "battery" -> if (batteryOk(ctx)) {
                Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)
            } else {
                Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, pkg)
            }
            else -> return
        }
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        (a ?: ctx).startActivity(intent)
    }
}

/// Уведомления: каналы, «на связи», сообщения, пропущенные звонки.
object Notes {
    const val CH_SERVICE = "service"
    const val CH_CALLS = "calls"
    const val CH_MESSAGES = "messages"
    const val CH_MISSED = "missed"
    private const val NOTIF_MISSED = 3

    fun channels(ctx: Context) {
        val nm = ctx.getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CH_SERVICE, "Фоновая связь", NotificationManager.IMPORTANCE_MIN).apply {
                description = "Постоянное уведомление, пока NetLyro на связи с сервером"
                setShowBadge(false)
            }
        )
        nm.createNotificationChannel(
            NotificationChannel(CH_CALLS, "Входящие звонки", NotificationManager.IMPORTANCE_HIGH).apply {
                setSound(
                    RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE),
                    AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE)
                        .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION).build()
                )
                enableVibration(true)
                vibrationPattern = longArrayOf(0, 800, 600, 800, 600)
                lockscreenVisibility = Notification.VISIBILITY_PUBLIC
            }
        )
        nm.createNotificationChannel(
            NotificationChannel(CH_MESSAGES, "Сообщения", NotificationManager.IMPORTANCE_HIGH).apply {
                lockscreenVisibility = Notification.VISIBILITY_PRIVATE
            }
        )
        nm.createNotificationChannel(NotificationChannel(CH_MISSED, "Пропущенные звонки", NotificationManager.IMPORTANCE_DEFAULT))
    }

    fun openApp(ctx: Context): PendingIntent = PendingIntent.getActivity(
        ctx, 0,
        Intent(ctx, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    fun service(ctx: Context): Notification = NotificationCompat.Builder(ctx, CH_SERVICE)
        .setSmallIcon(R.drawable.ic_stat_netlyro)
        .setContentTitle("NetLyro на связи")
        .setOngoing(true)
        .setShowWhen(false)
        .setPriority(NotificationCompat.PRIORITY_MIN)
        .setContentIntent(openApp(ctx))
        .build()

    @SuppressLint("MissingPermission")
    fun notify(ctx: Context, id: Int, n: Notification) {
        try {
            NotificationManagerCompat.from(ctx).notify(id, n)
        } catch (e: SecurityException) {
            Log.w(TAG, "уведомления запрещены: $e")
        }
    }

    // Текст сообщения в уведомление не попадает — только от кого.
    fun message(ctx: Context, chat: String, name: String) {
        notify(
            ctx, 100 + (chat.hashCode() and 0xffff),
            NotificationCompat.Builder(ctx, CH_MESSAGES)
                .setSmallIcon(R.drawable.ic_stat_netlyro)
                .setContentTitle(name)
                .setContentText("Новое сообщение")
                .setCategory(NotificationCompat.CATEGORY_MESSAGE)
                .setAutoCancel(true)
                .setContentIntent(openApp(ctx))
                .build()
        )
    }

    fun missed(ctx: Context, name: String) {
        notify(
            ctx, NOTIF_MISSED,
            NotificationCompat.Builder(ctx, CH_MISSED)
                .setSmallIcon(R.drawable.ic_stat_netlyro)
                .setContentTitle("Пропущенный звонок")
                .setContentText(name)
                .setCategory(NotificationCompat.CATEGORY_MISSED_CALL)
                .setAutoCancel(true)
                .setContentIntent(openApp(ctx))
                .build()
        )
    }
}

/// Звонки: уведомление входящего, «идёт звонок», экран поверх блокировки, датчик приближения.
object Calls {
    const val NOTIF_INCOMING = 2
    const val ACTION_ANSWER = "io.github.uproxe.netlyro.ANSWER"
    const val ACTION_SHOW = "io.github.uproxe.netlyro.SHOW_CALL"
    const val ACTION_DECLINE = "io.github.uproxe.netlyro.DECLINE"
    const val ACTION_HANGUP = "io.github.uproxe.netlyro.HANGUP"
    private var proximity: PowerManager.WakeLock? = null
    private var overLock = false

    private fun activityIntent(ctx: Context, action: String, id: String, code: Int): PendingIntent =
        PendingIntent.getActivity(
            ctx, code,
            Intent(ctx, MainActivity::class.java).setAction(action).putExtra("call", id)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )

    fun receiverIntent(ctx: Context, action: String, id: String, code: Int): PendingIntent =
        PendingIntent.getBroadcast(
            ctx, code,
            Intent(ctx, CallActionReceiver::class.java).setAction(action).putExtra("call", id),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )

    fun incoming(ctx: Context, id: String, name: String) {
        Notes.channels(ctx)
        val show = activityIntent(ctx, ACTION_SHOW, id, 10)
        val person = Person.Builder().setName(name).setImportant(true).build()
        val n = NotificationCompat.Builder(ctx, Notes.CH_CALLS)
            .setSmallIcon(R.drawable.ic_stat_netlyro)
            .setContentTitle(name)
            .setContentText("Входящий звонок NetLyro")
            .setCategory(NotificationCompat.CATEGORY_CALL)
            .setPriority(NotificationCompat.PRIORITY_MAX)
            .setVisibility(NotificationCompat.VISIBILITY_PUBLIC)
            .setOngoing(true)
            .setAutoCancel(false)
            .setContentIntent(show)
            .setFullScreenIntent(show, true)
            .setStyle(
                NotificationCompat.CallStyle.forIncomingCall(
                    person,
                    receiverIntent(ctx, ACTION_DECLINE, id, 12),
                    activityIntent(ctx, ACTION_ANSWER, id, 11),
                )
            )
            .build()
        // Мелодия звонит, пока уведомление не уберут.
        n.flags = n.flags or Notification.FLAG_INSISTENT
        Notes.notify(ctx, NOTIF_INCOMING, n)
    }

    fun ongoing(ctx: Context, id: String, name: String) {
        NotificationManagerCompat.from(ctx).cancel(NOTIF_INCOMING)
        NetLyroService.call = Pair(id, name)
        NetLyroService.refresh(ctx)
    }

    fun ended(ctx: Context, name: String, missed: Boolean) {
        Sounds.stop()
        NotificationManagerCompat.from(ctx).cancel(NOTIF_INCOMING)
        if (NetLyroService.call != null) {
            NetLyroService.call = null
            NetLyroService.refresh(ctx)
        }
        if (missed) Notes.missed(ctx, name)
        FlutterHost.activity?.get()?.let { screen(it, false, false) }
    }

    fun ongoingNotification(ctx: Context, id: String, name: String): Notification {
        val person = Person.Builder().setName(name).setImportant(true).build()
        return NotificationCompat.Builder(ctx, Notes.CH_SERVICE)
            .setSmallIcon(R.drawable.ic_stat_netlyro)
            .setContentTitle(name)
            .setContentText("Идёт звонок")
            .setCategory(NotificationCompat.CATEGORY_CALL)
            .setOngoing(true)
            .setUsesChronometer(true)
            .setContentIntent(activityIntent(ctx, ACTION_SHOW, id, 13))
            .setStyle(NotificationCompat.CallStyle.forOngoingCall(person, receiverIntent(ctx, ACTION_HANGUP, id, 14)))
            .build()
    }

    /// Экран звонка поверх блокировки (только на время звонка) и выключение экрана у уха.
    fun screen(a: MainActivity, on: Boolean, prox: Boolean) {
        a.runOnUiThread {
            if (Build.VERSION.SDK_INT >= 27) {
                a.setShowWhenLocked(on)
                a.setTurnScreenOn(on)
            } else {
                @Suppress("DEPRECATION")
                val f = WindowManager.LayoutParams.FLAG_SHOW_WHEN_LOCKED or WindowManager.LayoutParams.FLAG_TURN_SCREEN_ON
                if (on) a.window.addFlags(f) else a.window.clearFlags(f)
            }
            if (on) {
                overLock = overLock || a.getSystemService(KeyguardManager::class.java).isKeyguardLocked
            } else if (overLock) {
                // Звонок пришёл на заблокированный телефон — после него вернуть экран блокировки.
                overLock = false
                a.moveTaskToBack(true)
            }
            val pm = a.getSystemService(PowerManager::class.java)
            if (on && prox && pm.isWakeLockLevelSupported(PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK)) {
                if (proximity == null) {
                    proximity = pm.newWakeLock(PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK, "netlyro:call").apply {
                        acquire(4 * 60 * 60 * 1000L)
                    }
                }
            } else {
                proximity?.let { if (it.isHeld) it.release() }
                proximity = null
            }
        }
    }
}

/// Мелодия входящего (когда приложение на экране) и гудки вызова.
object Sounds {
    private var ringtone: Ringtone? = null
    private var tone: ToneGenerator? = null
    private var vibrator: Vibrator? = null

    fun play(ctx: Context, op: String) {
        stop()
        try {
            when (op) {
                "ring" -> {
                    ringtone = RingtoneManager.getRingtone(ctx, RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE))?.apply {
                        audioAttributes = AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE).build()
                        if (Build.VERSION.SDK_INT >= 28) isLooping = true
                        play()
                    }
                    @Suppress("DEPRECATION")
                    vibrator = (ctx.getSystemService(Context.VIBRATOR_SERVICE) as? Vibrator)?.apply {
                        vibrate(VibrationEffect.createWaveform(longArrayOf(0, 800, 600), 0))
                    }
                }
                "ringback" -> tone = ToneGenerator(AudioManager.STREAM_VOICE_CALL, 70).apply {
                    startTone(ToneGenerator.TONE_SUP_RINGTONE)
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "звук $op: $e")
        }
    }

    fun stop() {
        try {
            ringtone?.stop()
            tone?.stopTone()
            tone?.release()
            vibrator?.cancel()
        } catch (_: Exception) {
        }
        ringtone = null
        tone = null
        vibrator = null
    }
}

/// Служба «на связи»: держит процесс и движок, пока экран закрыт. Во время звонка — тип «звонок»
/// и «микрофон» (иначе система отключит микрофон, если свернуть приложение посреди разговора).
class NetLyroService : Service() {
    companion object {
        private const val NOTIF_ID = 1
        @Volatile
        var call: Pair<String, String>? = null
        private var instance: NetLyroService? = null

        fun start(ctx: Context) {
            try {
                ContextCompat.startForegroundService(ctx, Intent(ctx, NetLyroService::class.java))
            } catch (e: Exception) {
                Log.w(TAG, "служба не запущена: $e")
            }
        }

        /// Сменить уведомление и тип работающей службы (звонок начался или закончился). Служба
        /// делает это сама — запускать её заново из фона Android не всегда разрешает.
        fun refresh(ctx: Context) {
            val s = instance
            if (s != null) {
                s.foreground()
            } else if (call != null ||
                ctx.getSharedPreferences("netlyro", Context.MODE_PRIVATE).getBoolean("service", false)
            ) {
                start(ctx)
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        instance = this
        Notes.channels(this)
        FlutterHost.ensure(this)
    }

    override fun onDestroy() {
        if (instance === this) instance = null
        super.onDestroy()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        foreground()
        return START_STICKY
    }

    fun foreground() {
        val c = call
        val n = if (c != null) Calls.ongoingNotification(this, c.first, c.second) else Notes.service(this)
        val mic = ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED
        var type = 0
        if (Build.VERSION.SDK_INT >= 34) type = ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
        if (c != null && mic && Build.VERSION.SDK_INT >= 30) {
            type = type or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE or ServiceInfo.FOREGROUND_SERVICE_TYPE_PHONE_CALL
        }
        try {
            ServiceCompat.startForeground(this, NOTIF_ID, n, type)
        } catch (e: Exception) {
            // Например, микрофон нельзя включить из фона — остаёмся службой «на связи».
            Log.w(TAG, "служба: тип $type не принят: $e")
            val base = if (Build.VERSION.SDK_INT >= 34) ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE else 0
            try {
                ServiceCompat.startForeground(this, NOTIF_ID, n, base)
            } catch (e2: Exception) {
                Log.w(TAG, "служба не запущена: $e2")
                stopSelf()
            }
        }
    }
}

/// Кнопки «Отклонить» и «Завершить» в уведомлениях.
class CallActionReceiver : BroadcastReceiver() {
    override fun onReceive(ctx: Context, intent: Intent) {
        val id = intent.getStringExtra("call") ?: return
        val action = when (intent.action) {
            Calls.ACTION_DECLINE -> "decline"
            Calls.ACTION_HANGUP -> "hangup"
            else -> return
        }
        Sounds.stop()
        NotificationManagerCompat.from(ctx).cancel(Calls.NOTIF_INCOMING)
        FlutterHost.ensure(ctx)
        FlutterHost.toDart("callAction", mapOf("action" to action, "id" to id))
    }
}

/// После перезагрузки и обновления — снова на связи (если служба была включена).
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(ctx: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED && intent.action != Intent.ACTION_MY_PACKAGE_REPLACED) return
        if (ctx.getSharedPreferences("netlyro", Context.MODE_PRIVATE).getBoolean("service", false)) {
            NetLyroService.start(ctx)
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

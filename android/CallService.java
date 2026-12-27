package app.talknative.preview;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

/** Keeps an explicitly joined call alive when the Activity loses its surface.
 * The media worker holds the request exactly as long as it owns the devices. */
public final class CallService extends Service {
    private static int sequence;
    private static Request current;
    private Request running;

    private static final class Request {
        final int id = ++sequence;
        final CountDownLatch ready = new CountDownLatch(1);
        volatile boolean started;
    }

    // Only the Rust blocking media worker calls begin. A rejected request must
    // fail before the call reports media readiness or starts another capture.
    static int begin(Context context, int devices) {
        Request request;
        synchronized (CallService.class) {
            if (current != null) return 0;
            request = new Request();
            current = request;
        }
        try {
            context.startForegroundService(new Intent(context, CallService.class)
                    .putExtra("id", request.id).putExtra("devices", devices));
            if (request.ready.await(4, TimeUnit.SECONDS) && request.started) return request.id;
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        } catch (RuntimeException e) {
            // Foreground launch denied or permission revoked.
        }
        end(context, request.id);
        return 0;
    }

    static synchronized void end(Context context, int id) {
        if (current == null || current.id != id) return;
        current = null;
        context.stopService(new Intent(context, CallService.class));
    }

    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        synchronized (CallService.class) {
            if (intent == null || current == null || current.id != intent.getIntExtra("id", 0)) {
                stopSelfResult(startId);
                return START_NOT_STICKY;
            }
            running = current;
            try {
                getSystemService(NotificationManager.class).createNotificationChannel(
                        new NotificationChannel("active-call", "Ongoing calls", NotificationManager.IMPORTANCE_LOW));
                PendingIntent open = PendingIntent.getActivity(this, 0,
                        new Intent(this, TalkActivity.class), PendingIntent.FLAG_IMMUTABLE);
                Notification.Builder builder = new Notification.Builder(this, "active-call")
                        .setSmallIcon(android.R.drawable.sym_call_outgoing)
                        .setContentTitle("Talk Native call in progress")
                        .setContentText("Return to the call")
                        .setContentIntent(open).setOngoing(true).setCategory(Notification.CATEGORY_CALL);
                if (Build.VERSION.SDK_INT >= 31) {
                    builder.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE);
                }
                if (Build.VERSION.SDK_INT >= 29) {
                    int type = ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK;
                    int devices = intent.getIntExtra("devices", 0);
                    if (Build.VERSION.SDK_INT >= 30) {
                        if ((devices & 1) != 0) type |= ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA;
                        if ((devices & 2) != 0) type |= ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE;
                    }
                    startForeground(21, builder.build(), type);
                } else {
                    startForeground(21, builder.build());
                }
                running.started = true;
            } catch (RuntimeException e) {
                stopSelfResult(startId);
            } finally {
                running.ready.countDown();
            }
        }
        return START_NOT_STICKY;
    }

    @Override public void onDestroy() {
        synchronized (CallService.class) {
            if (current == running) current = null;
        }
        super.onDestroy();
    }
    @Override public IBinder onBind(Intent intent) { return null; }
}

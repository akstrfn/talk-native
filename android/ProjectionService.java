package app.talknative.preview;

import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.content.res.Configuration;
import android.graphics.PixelFormat;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.util.DisplayMetrics;
import java.nio.ByteBuffer;

/** A single-use system grant. The intent and pixels never leave this process
 * except as video in the explicitly selected call. */
public final class ProjectionService extends Service {
    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private static final byte[] EMPTY = new byte[0];
    private static int pending;
    private static int status;
    private static ProjectionService current;
    private MediaProjection projection;
    private ImageReader reader;
    private VirtualDisplay display;
    private byte[] pixels;
    private int ticket;
    private final MediaProjection.Callback callback = new MediaProjection.Callback() {
        @Override public void onStop() { stop(ticket); }
        @Override public void onCapturedContentResize(int width, int height) {
            if (width > 0 && height > 0) resize(width, height);
        }
    };

    static synchronized boolean request(Activity activity, int id) {
        if (pending != 0 || current != null) return false;
        pending = id;
        status = 0;
        MAIN.post(() -> {
            synchronized (ProjectionService.class) {
                if (pending != id) return;
                try {
                    MediaProjectionManager manager = activity.getSystemService(MediaProjectionManager.class);
                    activity.startActivityForResult(manager.createScreenCaptureIntent(), id);
                } catch (RuntimeException e) {
                    status = -1;
                }
            }
        });
        return true;
    }

    static synchronized void consent(Activity activity, int id, int result, Intent data) {
        if (pending != id || status != 0 || current != null) return;
        if (result != Activity.RESULT_OK || data == null) {
            status = -2;
            return;
        }
        try {
            activity.startForegroundService(new Intent(activity, ProjectionService.class)
                    .putExtra("request", id).putExtra("consent", data));
        } catch (RuntimeException e) {
            status = -1;
        }
    }

    static synchronized int state(int id) { return pending == id ? status : -1; }

    static synchronized void stop(int id) {
        if (pending != id) return;
        pending = 0;
        status = -1;
        ProjectionService service = current;
        if (service != null) MAIN.post(service::release);
    }

    static synchronized byte[] frame(int id, int expectedSize) {
        // Rotation can swap width and height without changing byte count.
        // Never return a frame for the previous GStreamer caps.
        if (pending != id || current == null || status <= 0 || status != expectedSize) return null;
        return current.copyFrame();
    }

    // The Rust media worker requests at most 15 frames/s. Drop older images,
    // copy only visible pixels (row stride often includes padding), then
    // release the producer's image before passing the bytes across JNI.
    private byte[] copyFrame() {
        try (Image image = reader.acquireLatestImage()) {
            if (image == null) return EMPTY;
            Image.Plane plane = image.getPlanes()[0];
            int row = reader.getWidth() * 4;
            if (plane.getPixelStride() != 4 || plane.getRowStride() < row) {
                stop(ticket);
                return null;
            }
            ByteBuffer source = plane.getBuffer();
            for (int y = 0; y < reader.getHeight(); y++) {
                source.position(y * plane.getRowStride());
                source.get(pixels, y * row, row);
            }
            return pixels;
        }
    }

    @SuppressWarnings("deprecation")
    @Override public int onStartCommand(Intent intent, int flags, int startId) {
        synchronized (ProjectionService.class) {
            int id = intent == null ? 0 : intent.getIntExtra("request", 0);
            if (id == 0 || id != pending || current != null) {
                if (current == null) stopSelf(startId);
                return START_NOT_STICKY;
            }
            ticket = id;
            current = this;
            try {
                NotificationManager manager = getSystemService(NotificationManager.class);
                manager.createNotificationChannel(new NotificationChannel("sharing", "Screen sharing",
                        NotificationManager.IMPORTANCE_LOW));
                PendingIntent open = PendingIntent.getActivity(this, 0, new Intent(this, TalkActivity.class),
                        PendingIntent.FLAG_IMMUTABLE);
                Notification notification = new Notification.Builder(this, "sharing")
                        .setSmallIcon(android.R.drawable.ic_menu_share)
                        .setContentTitle("Sharing your screen in Talk Native")
                        .setContentText("Return to the call to stop sharing.")
                        .setContentIntent(open).setOngoing(true).build();
                if (Build.VERSION.SDK_INT >= 29) {
                    startForeground(23, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION);
                } else {
                    startForeground(23, notification);
                }
                Intent grant = intent.getParcelableExtra("consent");
                projection = getSystemService(MediaProjectionManager.class)
                        .getMediaProjection(Activity.RESULT_OK, grant);
                projection.registerCallback(callback, MAIN);
                resize(0, 0);
            } catch (RuntimeException e) {
                stop(id);
            }
        }
        return START_NOT_STICKY;
    }

    @Override public void onConfigurationChanged(Configuration config) {
        super.onConfigurationChanged(config);
        // Before Android 14 the projection always covers the full screen.
        if (Build.VERSION.SDK_INT < 34) resize(0, 0);
    }

    // One virtual display per consent. Replace only its surface when
    // the screen rotates or a shared app changes its window size.
    @SuppressWarnings("deprecation")
    private void resize(int sourceWidth, int sourceHeight) {
        synchronized (ProjectionService.class) {
            if (current != this || pending != ticket) return;
            ImageReader next = null;
            try {
                DisplayMetrics metrics = new DisplayMetrics();
                getSystemService(DisplayManager.class).getDisplay(0).getRealMetrics(metrics);
                if (sourceWidth == 0) {
                    sourceWidth = metrics.widthPixels;
                    sourceHeight = metrics.heightPixels;
                }
                double scale = Math.min(1.0, 1280.0 / Math.max(sourceWidth, sourceHeight));
                int width = Math.max(2, (int) (sourceWidth * scale) & ~1);
                int height = Math.max(2, (int) (sourceHeight * scale) & ~1);
                int size = (width << 16) | height;
                if (size == status) return;
                next = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 3);
                if (display == null) {
                    display = projection.createVirtualDisplay("Talk Native", width, height, metrics.densityDpi,
                            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, next.getSurface(), null, MAIN);
                    if (display == null) throw new IllegalStateException();
                } else {
                    // Detach the old surface before changing the display bounds.
                    // Mirroring into the previous aspect ratio during rotation
                    // can leave the new capture translated off the screen.
                    display.setSurface(null);
                    display.resize(width, height, metrics.densityDpi);
                    display.setSurface(next.getSurface());
                }
                if (reader != null) reader.close();
                reader = next;
                pixels = new byte[width * height * 4];
                status = size;
            } catch (RuntimeException e) {
                if (next != null) next.close();
                stop(ticket);
            }
        }
    }

    private void release() {
        synchronized (ProjectionService.class) {
            if (current != this) return;
            current = null;
            if (pending == ticket) pending = 0;
            if (display != null) display.release();
            if (reader != null) reader.close();
            if (projection != null) {
                projection.unregisterCallback(callback);
                projection.stop();
            }
            display = null;
            reader = null;
            projection = null;
            pixels = null;
            stopForeground(STOP_FOREGROUND_REMOVE);
            stopSelf();
        }
    }

    @Override public void onDestroy() {
        release();
        super.onDestroy();
    }
    @Override public IBinder onBind(Intent intent) { return null; }
}

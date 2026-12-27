package app.talknative.preview;

import android.app.NativeActivity;
import android.app.Notification;
import android.app.NotificationManager;
import android.app.NotificationChannel;
import android.app.PendingIntent;
import android.os.Build;
import android.os.SystemClock;
import android.Manifest;
import android.content.pm.PackageManager;
import android.hardware.Camera;
import android.hardware.display.DisplayManager;
import java.util.ArrayList;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import android.util.AtomicFile;
import android.view.View;
import java.io.File;
import java.io.DataInputStream;
import java.io.FileInputStream;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.security.KeyStore;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/** Android services for the Slint NativeActivity. Credential calls are serialized
 * on the Rust profile worker, never on an Android or Slint UI thread. */
public final class TalkActivity extends NativeActivity {
    @Override protected void onCreate(android.os.Bundle state) {
        System.loadLibrary("gstreamer_android");
        try {
            org.freedesktop.gstreamer.GStreamer.init(getApplicationContext());
        } catch (Exception e) {
            throw new IllegalStateException("Media initialization failed", e);
        }
        if (state != null) pendingLogin = state.getByteArray(LOGIN_STATE);
        super.onCreate(state);

        // After Slint clears focus, Android can keep serving the old text
        // editor. A hardware key can then reopen the IME and edit the draft.
        View content = findViewById(android.R.id.content);
        content.setFocusableInTouchMode(true);
        content.getViewTreeObserver().addOnGlobalFocusChangeListener((previous, current) -> {
            if (current == null && previous != null && previous.onCheckIsTextEditor()) {
                content.post(() -> {
                    if (content.hasWindowFocus() && !content.hasFocus()) content.requestFocus();
                });
            }
        });
    }

    private static final String KEY = "talk-native-accounts-v1";
    private static final int IV_BYTES = 12;

    private synchronized SecretKey accountKey(boolean create) throws Exception {
        KeyStore store = KeyStore.getInstance("AndroidKeyStore");
        store.load(null);
        SecretKey key = (SecretKey) store.getKey(KEY, null);
        if (key != null || !create) return key;
        KeyGenerator generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
        generator.init(new KeyGenParameterSpec.Builder(KEY,
                KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256).build());
        return generator.generateKey();
    }

    private AtomicFile credentialFile(String id) {
        if (!id.matches("[A-Za-z0-9_-]{1,128}")) throw new IllegalArgumentException();
        return new AtomicFile(new File(getNoBackupFilesDir(), "login-" + id));
    }

    public String readCredential(String id) throws Exception {
        AtomicFile file = credentialFile(id);
        // Open first so AtomicFile can restore a previous version after an
        // interrupted write, including the backup used on Android 9.
        byte[] sealed;
        try (FileInputStream input = file.openRead()) {
            long size = input.getChannel().size();
            if (size <= IV_BYTES + 16 || size > 65536) throw new IOException();
            sealed = new byte[(int) size];
            new DataInputStream(input).readFully(sealed);
        } catch (FileNotFoundException e) {
            if (file.getBaseFile().exists()) throw e;
            return "";
        }
        return unseal(id, sealed);
    }

    private String unseal(String id, byte[] sealed) throws Exception {
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.DECRYPT_MODE, accountKey(false),
                new GCMParameterSpec(128, sealed, 0, IV_BYTES));
        cipher.updateAAD(id.getBytes(StandardCharsets.UTF_8));
        return new String(cipher.doFinal(sealed, IV_BYTES, sealed.length - IV_BYTES), StandardCharsets.UTF_8);
    }

    private byte[] seal(String id, String token) throws Exception {
        Cipher cipher = Cipher.getInstance("AES/GCM/NoPadding");
        cipher.init(Cipher.ENCRYPT_MODE, accountKey(true));
        cipher.updateAAD(id.getBytes(StandardCharsets.UTF_8));
        byte[] iv = cipher.getIV();
        byte[] sealed = cipher.doFinal(token.getBytes(StandardCharsets.UTF_8));
        if (iv.length != IV_BYTES || iv.length + sealed.length > 65536) throw new IOException();
        return java.nio.ByteBuffer.allocate(iv.length + sealed.length).put(iv).put(sealed).array();
    }

    public void writeCredential(String id, String token) throws Exception {
        AtomicFile file = credentialFile(id);
        byte[] sealed = seal(id, token);
        FileOutputStream out = file.startWrite();
        try {
            out.write(sealed);
            file.finishWrite(out);
        } catch (IOException e) {
            file.failWrite(out);
            throw e;
        }
    }

    public void eraseCredential(String id) throws IOException {
        AtomicFile file = credentialFile(id);
        file.delete();
        if (file.getBaseFile().exists()) throw new IOException();
    }

    // A task can outlive our process while the browser is in front. Keep
    // only ciphertext in saved instance state. The colon separates the AAD
    // from every valid saved credential ID. No keystore calls on the UI thread.
    private static final String LOGIN_STATE = "talk:login-v2";
    private volatile byte[] pendingLogin;
    private volatile long loginStarted;

    public void checkpointLogin(String request) throws Exception {
        loginStarted = SystemClock.elapsedRealtime();
        pendingLogin = seal(LOGIN_STATE, loginStarted + ":" + request);
    }

    public long loginRemainingMillis() {
        long age = SystemClock.elapsedRealtime() - loginStarted;
        return pendingLogin == null || age < 0 ? 0 : Math.max(0, 20 * 60 * 1000 - age);
    }

    @Override protected void onSaveInstanceState(android.os.Bundle state) {
        super.onSaveInstanceState(state);
        byte[] sealed = pendingLogin;
        if (sealed != null) state.putByteArray(LOGIN_STATE, sealed);
    }

    public String restoreLogin() throws Exception {
        byte[] sealed = pendingLogin;
        if (sealed == null) return "";
        String saved = unseal(LOGIN_STATE, sealed);
        int colon = saved.indexOf(':');
        loginStarted = Long.parseLong(saved.substring(0, colon));
        if (loginRemainingMillis() == 0) throw new IOException();
        return saved.substring(colon + 1);
    }

    public void clearLogin() { pendingLogin = null; }

    // Request IDs belong to one Activity. An old result must never satisfy
    // a second picker after a room change, logout or cancellation.
    // A system picker can pause or stop this activity. Bound the wait
    // independently of lifecycle events in case Android never calls back.
    private static final long PROMPT_TIMEOUT_MS = 120_000L;
    private int nextRequest = 100;
    private int picking;
    private long documentDeadline;
    private String selected;

    public synchronized int chooseDocument() {
        if (nextRequest >= 65535) return -1;
        int request = ++nextRequest;
        picking = request;
        documentDeadline = SystemClock.elapsedRealtime() + PROMPT_TIMEOUT_MS;
        selected = null;
        runOnUiThread(() -> {
            synchronized (TalkActivity.this) {
                if (picking != request || SystemClock.elapsedRealtime() >= documentDeadline) return;
            }
            Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT)
                    .addCategory(Intent.CATEGORY_OPENABLE)
                    .putExtra(Intent.EXTRA_LOCAL_ONLY, true)
                    .setType("*/*");
            try {
                startActivityForResult(intent, request);
            } catch (RuntimeException e) {
                finishDocument(request, "");
            }
        });
        return request;
    }

    private synchronized void finishDocument(int request, String value) {
        if (picking == request) selected = value;
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (request == projectionRequest) {
            if (SystemClock.elapsedRealtime() >= projectionDeadline) ProjectionService.stop(request);
            else ProjectionService.consent(this, request, result, data);
            return;
        }
        Uri uri = result == RESULT_OK && data != null ? data.getData() : null;
        if (uri != null && "content".equals(uri.getScheme()) && uri.getAuthority() != null
                && data.getClipData() == null && (data.getFlags() & Intent.FLAG_GRANT_READ_URI_PERMISSION) != 0) {
            finishDocument(request, uri.toString());
        } else {
            finishDocument(request, "");
        }
    }

    public synchronized String documentResult(int request) {
        if (picking != request) return "";
        String result = SystemClock.elapsedRealtime() >= documentDeadline ? "" : selected;
        if (result != null) {
            picking = 0;
            selected = null;
        }
        return result;
    }

    public String documentName(String uri) throws IOException {
        try (Cursor cursor = getContentResolver().query(Uri.parse(uri),
                new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (cursor == null || !cursor.moveToFirst() || cursor.isNull(0)) throw new IOException();
            return cursor.getString(0);
        }
    }

    public int openDocument(String uri, String name) throws IOException {
        if (!name.equals(documentName(uri))) throw new IOException();
        try (ParcelFileDescriptor file = getContentResolver().openFileDescriptor(Uri.parse(uri), "r")) {
            if (file == null) throw new IOException();
            return file.detachFd();
        }
    }

    private final CallAudio audio = new CallAudio();

    public String callOutputs() { return CallAudio.outputs(this); }
    public int beginAudio(int device) { return destroyed ? 0 : audio.start(this, device); }
    public boolean routeAudio(int id, int device) { return audio.route(id, device); }
    public boolean audioMatches(int id, int device) { return audio.matches(id, device); }
    public void endAudio(int id) { audio.stop(id); }

    private volatile int call;
    private volatile boolean destroyed;
    public int beginCall(int allowed) {
        if (!resumed || destroyed || (allowed & permissions()) != allowed) return 0;
        int id = CallService.begin(this, allowed);
        call = id;
        if (destroyed || (allowed & permissions()) != allowed) {
            endCall(id);
            return 0;
        }
        return id;
    }

    public void endCall(int id) { CallService.end(this, id); }

    public void hideKeyboard() {
        runOnUiThread(() -> {
            android.view.inputmethod.InputMethodManager keyboard =
                    getSystemService(android.view.inputmethod.InputMethodManager.class);
            keyboard.hideSoftInputFromWindow(getWindow().getDecorView().getWindowToken(), 0);
        });
    }

    private volatile int projectionRequest;
    private long projectionDeadline;

    public synchronized int chooseScreen() {
        if (!resumed || nextRequest >= 65535) return -1;
        int id = ++nextRequest;
        if (!ProjectionService.request(this, id)) return -1;
        projectionDeadline = SystemClock.elapsedRealtime() + PROMPT_TIMEOUT_MS;
        projectionRequest = id;
        return id;
    }

    public synchronized int screenState(int id) {
        int state = ProjectionService.state(id);
        // Only a pending grant expires. The Rust Cast releases it on error.
        if (state == 0 && SystemClock.elapsedRealtime() >= projectionDeadline) return -1;
        return state;
    }
    public byte[] screenFrame(int id, int size) { return ProjectionService.frame(id, size); }
    public void stopScreen(int id) { ProjectionService.stop(id); }

    @Override protected void onDestroy() {
        destroyed = true;
        audio.destroy();
        if (call != 0) endCall(call);
        if (projectionRequest != 0) ProjectionService.stop(projectionRequest);
        super.onDestroy();
    }

    private volatile int pendingCapture;
    private long captureDeadline;
    private volatile boolean resumed;

    @Override protected void onResume() {
        super.onResume();
        resumed = true;
        if (askNotifications) notificationPermission(false);
    }

    @Override protected void onPause() {
        resumed = false;
        super.onPause();
    }

    public void background() {
        runOnUiThread(() -> moveTaskToBack(true));
    }

    public int permissions() {
        int granted = 0;
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) granted |= 1;
        if (checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED) granted |= 2;
        return granted;
    }

    public synchronized boolean requestCapture(int mask) {
        if (!resumed || nextRequest >= 65535) return false;
        long now = SystemClock.elapsedRealtime();
        if (pendingCapture != 0 && now < captureDeadline) return false;
        pendingCapture = 0;
        captureDeadline = now + PROMPT_TIMEOUT_MS;
        int missing = mask & ~permissions();
        if (missing == 0) return true;
        int request = ++nextRequest;
        pendingCapture = request;
        runOnUiThread(() -> {
            ArrayList<String> permissions = new ArrayList<>();
            if ((missing & 1) != 0) permissions.add(Manifest.permission.CAMERA);
            if ((missing & 2) != 0) permissions.add(Manifest.permission.RECORD_AUDIO);
            synchronized (TalkActivity.this) {
                if (pendingCapture != request) return;
                if (!resumed || SystemClock.elapsedRealtime() >= captureDeadline) {
                    pendingCapture = 0;
                    return;
                }
            }
            requestPermissions(permissions.toArray(new String[0]), request);
        });
        return true;
    }

    @Override public synchronized void onRequestPermissionsResult(int request, String[] permissions, int[] grants) {
        super.onRequestPermissionsResult(request, permissions, grants);
        if (request == pendingCapture) pendingCapture = 0;
    }

    public synchronized int captureResult() {
        if (SystemClock.elapsedRealtime() >= captureDeadline) {
            pendingCapture = 0;
            return 0;
        }
        // Android can dispatch the permission result before onResume().
        if (pendingCapture != 0 || !resumed) return -1;
        return permissions();
    }

    // ahcsrc uses the integer IDs of the Android Camera API. Camera2 IDs
    // are strings and are not interchangeable with these indices.
    @SuppressWarnings("deprecation")
    public String cameras() {
        if ((permissions() & 1) == 0) return "";
        StringBuilder ids = new StringBuilder();
        Camera.CameraInfo info = new Camera.CameraInfo();
        for (int id = 0; id < Camera.getNumberOfCameras(); id++) {
            Camera.getCameraInfo(id, info);
            ids.append(info.facing == Camera.CameraInfo.CAMERA_FACING_FRONT ? 'F' : 'B');
        }
        return ids.toString();
    }

    // The Activity can keep its last configuration while another app
    // is in front. A live call must follow the actual display.
    public int displayRotation() {
        return getApplicationContext().getSystemService(DisplayManager.class)
                .getDisplay(android.view.Display.DEFAULT_DISPLAY).getRotation() * 90;
    }

    @SuppressWarnings("deprecation")
    public int cameraRotation(int id) {
        if ((permissions() & 1) == 0) return -1;
        Camera.CameraInfo info = new Camera.CameraInfo();
        Camera.getCameraInfo(id, info);
        int display = displayRotation();
        return (info.orientation + (info.facing == Camera.CameraInfo.CAMERA_FACING_FRONT
                ? display : -display) + 360) % 360;
    }

    private boolean askNotifications;

    public void notificationPermission(boolean explicit) {
        if (Build.VERSION.SDK_INT < 33) return;
        runOnUiThread(() -> {
            askNotifications = !resumed;
            if (!resumed || pendingCapture != 0
                    || checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                        == PackageManager.PERMISSION_GRANTED) return;
            android.content.SharedPreferences prefs = getSharedPreferences("permissions", MODE_PRIVATE);
            if (!explicit && prefs.getBoolean("asked", false)) return;
            prefs.edit().putBoolean("asked", true).apply();
            requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, 7);
        });
    }

    private Notification.Builder alert(String channel) {
        PendingIntent open = PendingIntent.getActivity(this, 0,
                new Intent(this, TalkActivity.class), PendingIntent.FLAG_IMMUTABLE);
        return new Notification.Builder(this, channel).setContentIntent(open)
                .setSmallIcon(android.R.drawable.stat_notify_chat)
                .setVisibility(Notification.VISIBILITY_PRIVATE);
    }

    public void incoming(boolean ringing) {
        runOnUiThread(() -> {
            NotificationManager manager = getSystemService(NotificationManager.class);
            if (!ringing) {
                manager.cancel(22);
                return;
            }
            if (!manager.areNotificationsEnabled()) return;
            NotificationChannel channel = new NotificationChannel("ringing", "Incoming calls",
                    NotificationManager.IMPORTANCE_HIGH);
            channel.setSound(null, null);
            manager.createNotificationChannel(channel);
            manager.notify(22, alert("ringing").setContentTitle("Incoming Talk call")
                    .setContentText("Open Talk Native to answer or decline").setCategory(Notification.CATEGORY_CALL)
                    .setOngoing(true).setTimeoutAfter(60000).build());
        });
    }

    public void message(String title, String body) {
        NotificationManager manager = getSystemService(NotificationManager.class);
        if (title.isEmpty() && body.isEmpty()) {
            manager.cancel(20);
            return;
        }
        if (!manager.areNotificationsEnabled()) return;
        NotificationChannel channel = new NotificationChannel("messages", "Messages",
                NotificationManager.IMPORTANCE_DEFAULT);
        // The separate "Play message sound" preference owns the bundled cue.
        channel.setSound(null, null);
        manager.createNotificationChannel(channel);
        manager.notify(20, alert("messages").setContentTitle(title).setContentText(body)
                .setCategory(Notification.CATEGORY_MESSAGE).setAutoCancel(true).build());
    }
}

package app.talknative.preview;

import android.content.Context;
import android.media.AudioDeviceInfo;
import android.media.AudioManager;
import android.os.Build;
import java.util.concurrent.atomic.AtomicInteger;

/** Owns the system communication route only for a joined call or speaker
 * test. The matching microphone is selected by Android. */
final class CallAudio {
    private static final AtomicInteger sequence = new AtomicInteger();
    private AudioManager manager;
    private int owner;
    private boolean selected;
    private boolean destroyed;
    private boolean speakerWasOn;

    // IDs are scoped to the connected device. The caller treats a vanished
    // device as unavailable. Never serialize names supplied by a headset.
    static String outputs(Context context) {
        AudioManager audio = context.getSystemService(AudioManager.class);
        if (Build.VERSION.SDK_INT < 31) {
            for (AudioDeviceInfo info : audio.getDevices(AudioManager.GET_DEVICES_OUTPUTS)) {
                if (info.getType() == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER) return "-1:Speakerphone";
            }
            return "";
        }
        StringBuilder list = new StringBuilder();
        for (AudioDeviceInfo info : audio.getAvailableCommunicationDevices()) {
            String label;
            switch (info.getType()) {
                case AudioDeviceInfo.TYPE_BUILTIN_EARPIECE: label = "Earpiece"; break;
                case AudioDeviceInfo.TYPE_BUILTIN_SPEAKER: label = "Speakerphone"; break;
                case AudioDeviceInfo.TYPE_WIRED_HEADSET:
                case AudioDeviceInfo.TYPE_WIRED_HEADPHONES: label = "Wired headset"; break;
                case AudioDeviceInfo.TYPE_BLE_HEADSET:
                case AudioDeviceInfo.TYPE_BLUETOOTH_SCO: label = "Bluetooth " + info.getId(); break;
                case AudioDeviceInfo.TYPE_USB_DEVICE:
                case AudioDeviceInfo.TYPE_USB_HEADSET: label = "USB audio " + info.getId(); break;
                case AudioDeviceInfo.TYPE_HEARING_AID: label = "Hearing aid"; break;
                default: label = "Audio device " + info.getId();
            }
            list.append(info.getId()).append(':').append(label).append('\n');
        }
        return list.toString();
    }

    @SuppressWarnings("deprecation")
    synchronized int start(Context context, int device) {
        if (destroyed || manager != null) return 0;
        manager = context.getSystemService(AudioManager.class);
        owner = sequence.incrementAndGet();
        try {
            if (Build.VERSION.SDK_INT < 31) speakerWasOn = manager.isSpeakerphoneOn();
            manager.setMode(AudioManager.MODE_IN_COMMUNICATION);
            if (route(owner, device)) return owner;
        } catch (RuntimeException e) {
            // Access or route availability may have changed since discovery.
        }
        close();
        return 0;
    }

    @SuppressWarnings("deprecation")
    synchronized boolean route(int id, int device) {
        if (manager == null || id != owner) return false;
        if (device == 0) {
            clearSelection();
            return true;
        }
        if (Build.VERSION.SDK_INT < 31) {
            if (device != -1) return false;
            manager.setSpeakerphoneOn(true);
            selected = true;
            return true;
        }
        for (AudioDeviceInfo info : manager.getAvailableCommunicationDevices()) {
            if (info.getId() == device && manager.setCommunicationDevice(info)) {
                selected = true;
                return true;
            }
        }
        return false;
    }

    // A successful setCommunicationDevice only acknowledges the request.
    // The device can also disconnect while the call is in progress.
    @SuppressWarnings("deprecation")
    synchronized boolean matches(int id, int device) {
        if (manager == null || id != owner || !selected) return false;
        if (Build.VERSION.SDK_INT < 31) return device == -1 && manager.isSpeakerphoneOn();
        AudioDeviceInfo current = manager.getCommunicationDevice();
        return current != null && current.getId() == device;
    }

    @SuppressWarnings("deprecation")
    private void clearSelection() {
        if (!selected) return;
        if (Build.VERSION.SDK_INT >= 31) manager.clearCommunicationDevice();
        else manager.setSpeakerphoneOn(speakerWasOn);
        selected = false;
    }

    synchronized void stop(int id) {
        if (id == owner) close();
    }

    synchronized void destroy() {
        destroyed = true;
        close();
    }

    private void close() {
        if (manager == null) return;
        try {
            clearSelection();
        } catch (RuntimeException ignored) {
            // The route may already have been removed.
        }
        try {
            manager.setMode(AudioManager.MODE_NORMAL);
        } catch (RuntimeException ignored) {
            // The audio service can disappear during process teardown.
        } finally {
            manager = null;
            selected = false;
        }
    }
}

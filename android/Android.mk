# Use the Android SDK's own bootstrap and static plugin registry. Rust links
# against the resulting single library, including the GLib and WebRTC APIs.
LOCAL_PATH := $(call my-dir)
GSTREAMER_INCLUDE_FONTS := no
GSTREAMER_INCLUDE_CA_CERTIFICATES := no
GSTREAMER_EXTRA_DEPS := gstreamer-app-1.0 gstreamer-base-1.0 gstreamer-webrtc-1.0 gstreamer-sdp-1.0 gio-2.0 gobject-2.0 glib-2.0
include $(GSTREAMER_ROOT)/share/gst-android/ndk-build/gstreamer-1.0.mk

# Installing Talk Native

This preview requires a Nextcloud account with Talk enabled. Check the [release notes](https://github.com/akstrfn/talk-native/releases) for the available platforms and known issues. No automatic updater runs in the app.

## Linux

The x86-64 AppImage targets Debian 13. It uses system OpenSSL 3, GStreamer 1.26 or newer, audio tools and desktop services. Distributions with older GStreamer releases, including stock Ubuntu 24.04, are outside this preview's support range. On Arch, use the native package below.

On Debian 13 install the following runtime packages. Your desktop also needs a Secret Service provider, a running PipeWire session with PulseAudio compatibility and the appropriate desktop portal backend.

```sh
sudo apt install gstreamer1.0-alsa gstreamer1.0-libav gstreamer1.0-nice gstreamer1.0-pipewire \
    gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad \
    pipewire-bin pulseaudio-utils libxkbcommon-x11-0 libssl3t64 xdg-desktop-portal
```

Make the AppImage executable. Move it to a permanent location before enabling **Settings → Startup and tray → Run on startup**. Keep the same path for updates, or toggle startup off and on after moving the file. On systems without FUSE, use the AppImage's `--appimage-extract-and-run` option.

Screen sharing and file selection require a portal backend that provides ScreenCast and FileChooser. X11 screenshot paste needs `xclip`. Spelling suggestions require Hunspell and a dictionary for your language.

### Arch Linux

Download the **Arch Linux** package from the [README](../README.md) and verify it against the signed checksums on the [release page](https://github.com/akstrfn/talk-native/releases). Install it with `sudo pacman -U` followed by the path to the downloaded `.pkg.tar.zst` file. On Plasma choose the KDE portal and KWallet providers.

To build from source instead, install `base-devel` and Git, then use the [package recipe](../archlinux/PKGBUILD) from a full Git checkout. GitHub's automatic source archives lack the Git metadata the recipe needs.

```sh
git clone https://github.com/akstrfn/talk-native.git
cd talk-native/archlinux
makepkg -si
```

## Windows

1. Extract the entire x64 ZIP and move the `Talk` folder to its permanent location.
2. Open `Talk\bin` and double-click **nextcloud-talk-native.exe**. You can also run **Talk.cmd** in the `Talk` folder. It starts the same executable.
3. For desktop access, create a shortcut to the EXE. Leave the EXE in place so it can find the DLLs in `bin` and the media plugins in `lib`.

Saved logins use Windows Credential Manager. For a temporary session run `bin\nextcloud-talk-native.exe --session-only` from the `Talk` folder. Screen sharing captures the entire primary screen. Windows N needs the Media Feature Pack.

## Android

Only install a signed APK from a published release. Android 9 or newer is required. Most phones use ARM64. Local test builds use a separate application ID and do not share sign-ins with release builds.

Approve the login in the browser, then return to Talk Native using Recents. Leave it in Recents until the account appears. Allow notifications for background alerts. Microphone and camera access are optional. Each screen share requires new consent. Use **Leave call** to end a call.

Messages and incoming calls rely on the client running. Android can suspend or terminate it between calls. There is no separate push service for a stopped app.

## Other systems

macOS builds have CI coverage. The default saved launch and native media are unavailable there. There is no supported macOS package.

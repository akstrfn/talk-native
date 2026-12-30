# Talk Native

An unofficial client for [**Nextcloud Talk**](https://nextcloud.com/talk/), built with Rust and Slint.

Chat, share files, record voice messages and join audio or video calls. Talk Native connects directly to your Nextcloud server. Messages and unsent drafts stay in memory while the app runs.

[![Talk Native showing a group chat with sample conversations](docs/talk-native.png)](docs/talk-native.png)

## Download v0.1.0 preview

[![Download the Linux x86-64 AppImage](docs/download-linux.svg)](https://github.com/akstrfn/talk-native/releases/download/v0.1.0/Talk-Native-x86_64.AppImage)
[![Download the Arch Linux x86-64 package](docs/download-arch.svg)](https://github.com/akstrfn/talk-native/releases/download/v0.1.0/nextcloud-talk-native-git-0.1.0.r1.gb1c3c49f5e00-1-x86_64.pkg.tar.zst)
[![Download the Windows x64 ZIP](docs/download-windows.svg)](https://github.com/akstrfn/talk-native/releases/download/v0.1.0/Talk-Native-windows-x64.zip)

[Installation and requirements](docs/install.md) · [Release notes, checksums and signatures](https://github.com/akstrfn/talk-native/releases/tag/v0.1.0)

- **Linux** — The AppImage requires OpenSSL 3 and GStreamer 1.26 or newer. On Arch Linux, use the native package.
- **Windows** — Extract the entire ZIP, then double-click `Talk\bin\nextcloud-talk-native.exe`. Keep the extracted folder together.

On first launch, enter your Nextcloud address and approve the sign-in in your browser.

[Using Talk Native](docs/usage.md) · [Building from source](docs/build.md) · [Security](SECURITY.md)

Talk Native is an independent project. It is not affiliated with or endorsed by Nextcloud GmbH.

## License

Talk Native is source-available under the [MIT + No Capture License (MITNC-1.1)](LICENSE).
The choice is a symbolic objection to Anthropic and other AI labs using public code while restricting public access to research tools they use internally.
The license defines exclusions by conduct. Third-party components retain their own licenses.

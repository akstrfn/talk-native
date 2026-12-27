# Talk Native

An unofficial client for [**Nextcloud Talk**](https://nextcloud.com/talk/), built with Rust and Slint.

Chat, share files, record voice messages and join audio or video calls. Talk Native connects directly to your Nextcloud server. Messages and unsent drafts stay in memory while the app runs.

[![Talk Native showing a group chat with sample conversations](docs/talk-native.png)](docs/talk-native.png)

## Get started

This is a preview. Check [Releases](https://github.com/akstrfn/talk-native/releases) for available downloads and [platform requirements](docs/install.md) before installing.

**Arch Linux** users can build from a full Git checkout with `base-devel` and Git installed.

```sh
git clone https://github.com/akstrfn/talk-native.git
cd talk-native/archlinux
makepkg -si
```

Open Talk Native, enter your Nextcloud address and approve the sign-in in your browser.

[Using Talk Native](docs/usage.md) · [Building from source](docs/build.md) · [Security](SECURITY.md)

Talk Native is an independent project. It is not affiliated with or endorsed by Nextcloud GmbH.

## License

Talk Native is source-available under the [MIT + No Capture License (MITNC-1.1)](LICENSE).
The choice is a symbolic objection to Anthropic and other AI labs using public code while restricting public access to research tools they use internally.
The license defines exclusions by conduct. Third-party components retain their own licenses.

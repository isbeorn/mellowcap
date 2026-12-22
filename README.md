# <img src="assets/logo.svg" alt="" width="36" align="absmiddle"> Mellowcap

Mellowcap is a screenshot and screen recording tool for Windows 11, written in Rust. It replaces Snipping Tool and captures high dynamic range (HDR) monitors without blown-out colors.

## Why captures look blown out on HDR monitors

On an HDR monitor, Windows brightens standard dynamic range (SDR) content, such as documents and web pages. You set the level with the **SDR content brightness** slider. If a capture tool doesn't undo that step, bright areas turn white and lose detail.

Mellowcap reads the full HDR image and divides it by that level before it saves a screenshot or encodes a video:

- **SDR content**: screenshots keep the exact colors the app drew
- **HDR highlights**: bright areas keep their detail, and only the pixels near them change
- **Recordings**: colors stay within 2 of 255 levels of the original

## Install Mellowcap from source

You need Windows 11 and [Rust](https://www.rust-lang.org/tools/install) with the MSVC toolchain. Run these commands in the project folder:

```powershell
cargo build --release
.\target\release\mellowcap.exe --install
```

The first command builds the app. The second copies it to your user profile, adds it to the Start menu and starts it now and at every sign-in. You don't need administrator rights.

Mellowcap then takes over these Snipping Tool shortcuts:

- **`Win+Shift+S` or `Print Screen`**: take a screenshot
- **`Win+Shift+R`**: record the screen
- **`Win+Shift+T`**: copy text from the screen

### Use the shortcuts over administrator windows

Some games and tools run as administrator. While one has focus, Windows hides these shortcuts from Mellowcap and opens Snipping Tool. Only `Ctrl+Print Screen` still takes a screenshot with Mellowcap.

To make all shortcuts work there, install the helper:

```powershell
.\target\release\mellowcap.exe --install-helper
```

Windows asks for administrator approval once. The helper starts at every sign-in, watches only for these shortcuts and tells Mellowcap to open. Mellowcap itself keeps running without administrator rights.

To remove only the helper, run the same command with `--remove-helper`.

### Uninstall Mellowcap

Open **Settings > Apps > Installed apps** and remove Mellowcap. This also removes the helper. The shortcuts then open Snipping Tool again.

## License

Mellowcap is available under the [MIT License](LICENSE).

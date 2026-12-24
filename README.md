# <img src="assets/logo.svg" alt="" width="36" align="absmiddle"> Mellowcap

Mellowcap is a screenshot and screen recording tool for Windows 11, written in Rust. It replaces Snipping Tool and captures high dynamic range (HDR) monitors without blown-out colors.

![The Mellowcap editor with a screenshot of a mushroom landscape. An arrow labeled "HDR highlight" points at the sun.](assets/screenshot.png)

## Why captures look blown out on HDR monitors

On an HDR monitor, Windows brightens standard dynamic range (SDR) content, such as documents and web pages. You set the level with the **SDR content brightness** slider. If a capture tool doesn't undo that step, bright areas turn white and lose detail.

Mellowcap reads the full HDR image and divides it by that level before it saves a screenshot or encodes a video:

- **SDR content**: screenshots keep the exact colors the app drew
- **HDR highlights**: bright areas keep their detail, and only areas that fade into them change
- **Recordings**: colors stay within 2 of 255 levels of the original

## Keep the HDR version

The files above are SDR and look right everywhere. Mellowcap can also keep the original brightness:

- **Screenshots**: if the screen shows HDR content, Mellowcap saves a second file whose name ends in `HDR.png`. Your edits go into both files. Apps that don't support HDR PNG files show this one with wrong colors.
- **Recordings**: turn on **Record HDR monitors in HDR** in the settings. Mellowcap then records HEVC or AV1 video in HDR10. This is off by default because not every player and website supports it.

The clipboard always gets the SDR version.

## Install Mellowcap

You need a 64-bit Intel or AMD PC with Windows 11. You don't need administrator rights:

1. Download `mellowcap.exe` from the [latest release](https://github.com/isbeorn/mellowcap/releases/latest).
2. Open PowerShell in the folder with the download.
3. Run this command:

```powershell
.\mellowcap.exe --install
```

The command copies Mellowcap to your user profile, adds it to the Start menu and starts it now and at every sign-in.

Mellowcap then takes over these Snipping Tool shortcuts:

- **`Win+Shift+S` or `Print Screen`**: take a screenshot
- **`Win+Shift+R`**: record the screen
- **`Win+Shift+T`**: copy text from the screen

### Use the shortcuts over administrator windows

Some games and tools run as administrator. While one has focus, Windows hides these shortcuts from Mellowcap and opens Snipping Tool. Only `Ctrl+Print Screen` still takes a screenshot with Mellowcap.

To make all shortcuts work there, install the helper:

```powershell
.\mellowcap.exe --install-helper
```

Windows asks for administrator approval once. The helper starts at every sign-in, watches only for these shortcuts and tells Mellowcap to open. Mellowcap itself keeps running without administrator rights.

To remove only the helper, run the same command with `--remove-helper`.

### Update Mellowcap

Download the new `mellowcap.exe` and run it with `--install` again. If you use the helper, also run it with `--install-helper`, because the first command doesn't update the helper.

### Uninstall Mellowcap

Open **Settings > Apps > Installed apps** and remove Mellowcap. This also removes the helper. The shortcuts then open Snipping Tool again.

## Build Mellowcap from source

You need Windows 11 and [Rust](https://www.rust-lang.org/tools/install) with the MSVC toolchain. Run these commands in the project folder:

```powershell
cargo build --release
.\target\release\mellowcap.exe --install
```

The first command builds the app. The second installs it the same way as the download.

## License

Mellowcap is available under the [MIT License](LICENSE).

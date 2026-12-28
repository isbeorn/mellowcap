# <img src="assets/logo.svg" alt="" width="36" align="absmiddle"> Mellowcap

Mellowcap is a screenshot and screen recording tool for Windows 11, written in Rust. It replaces Snipping Tool and captures high dynamic range (HDR) monitors without blown-out colors.

![The Mellowcap editor with a screenshot of a sunset over a lake. In the left half, labeled "Blown out", the sun is a white spot. In the right half, labeled "Mellowcap", the sun and the sky keep their colors.](assets/screenshot.png)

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

## Mellowcap compared with Snipping Tool

One full-screen 4K screenshot, copied to the clipboard and saved as PNG:

| | Mellowcap | Snipping Tool |
|---|---|---|
| Ready to paste | 9 ms | 85 ms |
| File saved | 17 ms | 267 ms |
| CPU time | 0.11 s | 0.97 s |
| Peak memory | 183 MB | 604 MB |
| Memory 5 seconds later | 53 MB | 0 MB, the app closes |
| Installed size | 1.4 MB | 613 MB |

What you get on an HDR monitor:

| | Mellowcap | Snipping Tool |
|---|---|---|
| SDR content | Exact colors | Too bright by default\* |
| HDR screenshots | SDR file and HDR file | SDR file only |
| Recordings | 60 fps, SDR or HDR10 | 30 fps, SDR only |

\* Snipping Tool has an HDR color corrector, which is off by default. With it on, bright areas keep their detail, but white turns light gray.

Snipping Tool comes with Windows, uses no memory between screenshots and works over administrator windows without a helper.

*Median values from December 2026 with Snipping Tool 11.2610.26.0, quick markup off, on Windows 11 with a Ryzen 9 7950X, a GeForce RTX 4090 and a 4K HDR monitor. Times start when the mouse button is released.*

## License

Mellowcap is available under the [MIT License](LICENSE).

# Third-party notices

Steamserver-Downloader is licensed under GPL-3.0-only.

Runtime/build dependencies retain their own licenses. Generate a machine-specific inventory with:

```powershell
cargo metadata --format-version 1 --locked > metadata.json
```

Notable components:

- Slint: GPL-3.0 option used for this open-source desktop application; alternative commercial licensing is offered upstream.
- Rust standard library and Cargo: MIT OR Apache-2.0.
- SteamCMD: downloaded separately from Valve's official endpoint; not redistributed in this repository.
- Windows DPAPI, Job Objects, and other Windows APIs: platform operating-system components.

No data from `dgibbs64/SteamCMD-AppID-List`, `WindowsGSM/SteamAppInfo`, or `Austrum-lab/steam-appdb` is bundled as a runtime dependency. Built-in catalog entries are manually maintained App ID/name seeds.

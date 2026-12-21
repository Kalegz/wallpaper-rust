# wallpaper-rust

Aplikasi wallpaper desktop native Windows 11 yang ringan, berjalan senyap di background melalui system tray, dan memprioritaskan **resolusi asli file**, **akurasi warna**, serta **kelancaran frame rate** di atas ukuran biner.

Dibangun langsung di atas **Win32 + Direct3D 11 / DXGI + Media Foundation** menggunakan Rust (`windows` crate), tanpa WebView2, Chromium, `wry`, atau `tao`.

## Fitur Utama

### 1. Pipeline Video Native (Media Foundation + Direct3D 11)
- Mendukung `.mp4`, `.mov`, `.m4v`, `.wmv`, `.mkv`, `.webm`, dan `.avi`.
- **Zero silent downscaling**: resolusi decode diikat ke resolusi penuh file (`MF_MT_FRAME_SIZE`) dan menghormati metadata `MF_MT_MINIMUM_DISPLAY_APERTURE` / `MF_MT_GEOMETRIC_APERTURE`, `MF_MT_PIXEL_ASPECT_RATIO`, dan `MF_MT_VIDEO_ROTATION`.
- **Hardware D3D11 Zero-Copy (`NV12` / `P010` 10-bit)** melalui `IMFDXGIDeviceManager` + `ID3D11Multithread`, dengan fallback otomatis ke CPU planar full-resolution jika decoder hardware tidak tersedia.
- **Konversi YUV → RGB akurat** dalam satu pass pixel shader HLSL (`BT.601`, `BT.709`, `BT.2020`, `SMPTE 240M`) serta penanganan nominal range `Limited (16–235)` vs `Full (0–255)`.
- **Sampling tajam**:
  - **Tajam (Bicubic Catmull-Rom)** sebagai filter default.
  - **Standar (Bilinear)** sebagai opsi ringan.
  - **Exact 1:1 pixel-for-pixel** saat resolusi sumber sama persis dengan output fisik tanpa rotasi/PAR non-1:1.
- **Frame pacing presisi** berbasis PTS (`QueryPerformanceCounter` + high-resolution waitable timer) dan seamless loop; anchor PTS di-reset mulus saat resume dari auto-pause (tanpa fast-forward maupun frame hitam).
- **Dedicated render thread**: D3D11 device, swap chain, decode video, dan audio berjalan di thread terpisah dari UI/Message loop, sehingga `TrackPopupMenu` (klik kanan tray) maupun dialog `GetOpenFileNameW` tidak pernah memblokir render/decode. Komunikasi via channel + auto-reset wake event, status live via `Arc<RwLock<_>>`, error via `PostMessageW`, dan `join()` bersih saat Exit.
- **Audio opsional (Mute by default)** melalui WASAPI shared mode terisolasi yang berhenti seketika saat pause/mute.

### 2. Wallpaper Gambar Statis & Shader HLSL
- **Gambar Statis** (`.png`, `.jpg`, `.jpeg`, `.bmp`, `.webp`): dimuat ke tekstur GPU resolusi penuh; mode 1:1 memakai `Load()` bit-exact, mode scaling non-1:1 memakai konversi linear-light (`_SRGB` + Catmull-Rom Bicubic / mipmap anisotropic saat downscale < 0.5x). Render bersifat **event-driven murni** (0% CPU saat idle).
- **Shader HLSL** (`.hlsl`): dikompilasi saat runtime via `D3DCompile` (`ps_5_0`), mendukung `iTime`, `iResolution`, dan `iMouse`, dilengkapi shader bawaan `assets/default.hlsl` yang di-embed ke dalam biner.

### 3. Desktop Embedding & Smart Auto-Pause
- Mendukung Windows 10/11 klasik (`WorkerW` sibling di atas `Progman`) maupun **Windows 11 24H2+** (`WorkerW` child di dalam `Progman`) setelah mengirim pesan `0x052C`, tanpa menutupi atau memblokir ikon desktop.
- **Per-Monitor DPI Aware V2** (`SetProcessDpiAwarenessContext`) dengan swap chain `DXGI_SWAP_EFFECT_FLIP_DISCARD` berukuran piksel fisik penuh dan responsif terhadap `WM_DISPLAYCHANGE` / `WM_DPICHANGED`.
- **Smart Auto-Pause**: jeda otomatis saat layar terkunci (`WTSRegisterSessionNotification`), aplikasi fullscreen/D3D eksklusif (`SHQueryUserNotificationState`), atau jendela foreground menutupi >= 90% monitor (mengabaikan shell desktop seperti `Progman`, `WorkerW`, `Shell_TrayWnd`, menu `#32768`, dan flyout XAML taskbar), dan langsung resume saat desktop kembali terlihat.
- **Resume instan berbasis `SetWinEventHook`** (`WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS`) untuk `EVENT_SYSTEM_FOREGROUND`, `MOVESIZEEND`, `MINIMIZESTART`/`MINIMIZEEND`, `EVENT_OBJECT_CLOAKED`/`UNCLOAKED`, dan `LOCATIONCHANGE` (dibatasi ke foreground window top-level). **Resume 0 ms** terjadi pada `EVENT_SYSTEM_MINIMIZESTART` (HWND yang sedang di-minimize diabaikan sementara dalam kalkulasi covered rect), sedangkan **pause diberi debounce 300 ms** agar Alt+Tab cepat tidak memicu stutter. Timer fallback 3 detik hanya menjadi jaring pengaman; setiap transisi mencatat `trigger=` ke `app.log`.

### 4. Taskbar Style (TranslucentTB-style, Tanpa Injeksi DLL)
- Gaya taskbar **Default (Bawaan Windows)**, **Clear**, **Blur**, dan **Acrylic** diterapkan murni dari luar proses melalui `SetWindowCompositionAttribute` (`WCA_ACCENT_POLICY = 19`) yang di-load dinamis dari `user32.dll`, ke `Shell_TrayWnd` dan semua `Shell_SecondaryTrayWnd` (multi-monitor).
- **Tanpa injeksi DLL, tanpa hooking ke `explorer.exe`, tanpa `InitializeXamlDiagnosticsEx`.**
- Atribut diterapkan ulang secara ringan (event `TaskbarCreated`, `WM_SETTINGCHANGE`, `WM_THEMECHANGED`, `WM_DISPLAYCHANGE`, serta timer 800 ms) hanya saat mode bukan Default; timer berhenti total saat mode Default. Saat Exit, taskbar dikembalikan ke `ACCENT_DISABLED`.
- Status registry `HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Themes\Personalize\EnableTransparency` dicatat ke `app.log` untuk diagnosis.
- **Catatan Windows 11 24H2+**: layer XAML taskbar (`Windows.UI.Composition.DesktopWindowContentBridge` / `BackgroundFill`) dapat menahan efek **Clear** sehingga taskbar tetap tampak solid tanpa modul ExplorerTAP. Mode **Blur** dan **Acrylic** umumnya tetap bekerja melalui accent policy, dengan syarat *Settings > Personalization > Colors > Transparency effects* aktif.

## Kontrol System Tray

Klik kanan ikon **wallpaper-rust** di system tray:
- Baris status live (mis. `Playing | 3840x2160 @ 60 fps → Output 2560x1440`)
- **Pause / Resume**
- **Pilih Wallpaper...** (membuka dialog file native Windows)
- **Mode Scale**: `Fill (Crop)`, `Fit (Letterbox)`, `Center (1:1 Native)`, `Stretch`
- **Scaling Filter**: `Tajam (Bicubic)`, `Standar (Bilinear)`
- **Target FPS**: `Native (Ikut Video)`, `30 FPS`, `60 FPS`, `120 FPS`
- **Taskbar Style**: `Default (Bawaan Windows)`, `Clear`, `Blur`, `Acrylic` (checkmark pada mode aktif; langsung diterapkan dan disimpan ke `config.json`)
- **Mute Audio Video** (aktif/muted secara default)
- **Auto-start Windows** (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`)
- **Reload Wallpaper / Shader**
- **Buka Folder Wallpaper** (`%USERPROFILE%\Pictures\wallpaper-rust`)
- **Buka Log** (`%LOCALAPPDATA%\wallpaper-rust\app.log`)
- **Exit**

## Lokasi Konfigurasi & Log

- Konfigurasi: `%APPDATA%\wallpaper-rust\config.json`
- Folder wallpaper default: `%USERPROFILE%\Pictures\wallpaper-rust`
- Log aplikasi: `%LOCALAPPDATA%\wallpaper-rust\app.log` (auto-rotasi ke `app.log.old` bila melebihi 2 MB)

## Build & Uji

Pastikan toolchain Rust (`msvc`) sudah terpasang, lalu jalankan dari folder `wallpaper-rust`:

```powershell
cargo check
cargo test
cargo clippy --all-targets
cargo build --release
```

Biner release berada di `target\release\wallpaper-rust.exe`.

### Flag Diagnostik CLI

Flag berikut menulis hasil diagnosa langsung ke `app.log` lalu keluar (tidak menyalakan daemon):

```powershell
.\target\release\wallpaper-rust.exe --self-check
.\target\release\wallpaper-rust.exe --dump-desktop-tree
.\target\release\wallpaper-rust.exe --dump-taskbar
.\target\release\wallpaper-rust.exe --probe-video "C:\path\ke\video.mp4"
```

`--dump-taskbar` mencatat ke `app.log` semua `Shell_TrayWnd` / `Shell_SecondaryTrayWnd`, child class di dalamnya (mis. `Windows.UI.Composition.DesktopWindowContentBridge`, `TrayNotifyWnd`), rect, hasil `GetProcAddress("SetWindowCompositionAttribute")`, dan nilai registry `EnableTransparency`.

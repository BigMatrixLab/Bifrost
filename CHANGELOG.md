# Changelog

Notable changes to Bifrost. Releases are published automatically from `main` as `v<version>-build<run>`.

## Unreleased

### Changed
- **Speed holds up on long, unreliable connections.** Until now every lost packet slowed the sender down, so a little packet loss on an overseas route could cut the speed to a small fraction. The sender now follows the speed at which data really arrives. In a simulation of a 50 Mbit/s route with a 230 ms round trip and 1 % loss, this raised the speed from 0.15 to over 4 MB/s. The sending device needs this version.
- **Folders download as fast as one big file.** Selected folders (or several files at once) now travel as one continuous package instead of file by file, so thousands of small files no longer each wait for a reply. Data that shrinks is compressed on the way; photos, videos and archives are sent as they are. No zip is made on either device: the files arrive in the same folders, with their modified dates, once everything is verified. Files that change or are locked during the transfer are downloaded separately. Both devices need this version; with an older one, folders still transfer file by file.
- **The website stands on its own:** the changelog, security policy and relay guide are pages on the site (`changelog/`, `security/`, `relay/`), built from the repository's Markdown on each deploy (`npm run build:docs`), and the site no longer links into the private repository. Download buttons for a platform with no published build are greyed out instead of saving an error message as a file.
- **Downloads work for everyone, straight from the website.** Each release is also copied to a Cloudflare R2 bucket. The website's buttons (`/download/windows`, `/download/macos`, `/download/android`) start the download immediately, even though the repository is private; interrupted downloads can resume. The site moves to a new Cloudflare Pages project deployed by CI (`getbifrost`, at https://getbifrost.pages.dev); the GitHub Pages copy is retired. Setup: [docs/DOWNLOADS.md](docs/DOWNLOADS.md).
- **The project is called Bifrost throughout:** the repository (github.com/BigMatrixLab/Bifrost), the crates (`bifrost-core`, `tauri-plugin-bifrost-android`), the Android plugin package, the log file (`bifrost.log`) and the environment variables (`BIFROST_LOG`, `BIFROST_DIAG` and the rest; the old `RELAYLESS_*` names still work). The app IDs, data folders, saved settings and the wire protocol keep their old names, so existing installs update in place and still work with older versions.
- **New logo everywhere:** the green cube mark (`src-tauri/icons/bifrost-mark-green.svg`), an isometric cube cut into six interlocking strokes, replaces the ring-and-bridge mark in the app, the window, tray, installer, Windows/macOS/Android icons, the Android transfer notification, the website (rail, footer, favicon, touch icon, social card and screenshots) and the README. Every icon is the mark on a transparent background, with no plate; `app-icon-small.svg` uses thicker strokes and wider cuts for 16 to 48 px (taskbar, title bar, tray). The shapes are computed by `src-tauri/icons/bifrost-mark.py`, which writes every SVG copy and the Android notification icon; then regenerate the PNG and ICO icons with `src-tauri/icons/generate.ps1`. The build re-embeds the Windows icon whenever `src-tauri/icons` changes.
- **The Windows installer matches the app:** dark pages and title bar, the logo in the sidebar and header, Space Grotesk text, a solid green main button with outlined HUD-style secondary buttons, green check boxes and radio buttons, bordered text fields and the app's segmented progress meter. The uninstaller uses the same look. Sources: `src-tauri/windows/` (NSIS hooks and template, the `bifrost_ui` drawing plugin with `bifrost-ui/build.ps1`, the fonts under the SIL OFL, and the art with its render script).
- **Renamed to Bifrost** (it was briefly Quanta, and before that Relayless), with a new icon (see the new logo above). The installer is `Bifrost-Setup-<version>-x64.exe` and installs as Bifrost; your devices, shares, history and settings carry over (they are stored under the same app ID). Uninstall the old "Quanta" or "Relayless" entry afterwards. New installs save downloads to `Downloads\Bifrost` (phones: `Download/Bifrost`); existing installs keep their folder. The wire protocol is unchanged, so Bifrost, Quanta and Relayless devices still work together.

### Added
- **Privacy receipts.** Every finished transfer keeps a receipt on the device: route (direct or relayed bytes), encryption, blocks verified, a file fingerprint shared by both devices, and what servers stored (nothing). Copy it as text.
- **History.** A month calendar with a dot per day sized by data moved (hover for the files), totals per device pair, and a breakdown by file type. Stored only on the device; keep it for 1 year (default), 90 days, 30 days, forever or not at all, with or without file names.
- **Safety words.** Five words derived from both devices' keys, shown when a device asks for access, while connecting, and on device lists.
- **Live speed graph** on Overview and Transfers: receive and send speed for the last two minutes, with markers for pauses, reconnects and route changes.
- **Sending is visible.** Files this device sends now appear in Transfers (new Sending tab), on Overview and on the phone Home screen, each with the receiver's progress, a percentage, speed, time left and a "Delivered and verified" state once the receiver has checked the file.
- Downloads show a percentage too.
- **Your own relay server:** Settings → Connection → Relay server. The free public relays are rate-limited (often around 1 Mbit/s); a self-hosted `iroh-relay` removes the limit. Guide: docs/RELAY.md.
- Relayed transfers are labelled **Relayed** (receiving and sending), with an explanation of why they're slow and how to fix it.
- Privacy section in Settings.
- New phone Home screen: big Send and Receive buttons, live speed, transfers in progress, this week's activity as dots, devices and your shared folders.
- Phone navigation trimmed to Home, Devices, Transfers and More; Shared folders, History, Activity and Settings open from More.
- Glass interface with a new dark theme and green accent, bundled Figtree typeface, new app icon.
- Phone layout: bottom-sheet dialogs, large two-line rows in the folder browser, tap to select, sort chips, a fixed download bar, and a save location you can pick without typing.
- Project website, contribution guide, security policy and architecture notes.
- **Multiple connections per sender** (MMCFTP-style): on long, lossy direct paths the receiver opens up to 8 QUIC connections to the same sender and keeps only as many as raise the speed. Settings → Connections per sender (1 = off). No change needed on the sender. Details: docs/MULTI_CONNECTION.md.
- **Devices on the map where they are.** The Network globe places this device and connected devices at the city their public IP address points to, for direct and relayed connections, and lists the places under it. Over a relay, devices learn each other's public IP through a new `Addr` request (older versions ignore it). Lookups go to ipinfo.io (ipwho.is if that fails), are cached for a day, and only cover public addresses. Turn it off in Settings → Privacy → Show devices on the map; devices then get made-up spots again.

### Changed
- The receiver now sends the sender a short receipt after a file is verified, so both keep a history entry. Older versions ignore it.
- **Protocol v2.** Chunks are sent in 1 MiB blocks, each with its own BLAKE3 hash, and can be resumed from a block offset.
- Download progress is saved per verified megabyte, so pausing or losing the connection keeps everything already received. Downloads started on earlier versions keep their progress.

### Fixed
- **Direct connections through stricter routers.** Bifrost used a new random UDP port on every start, so a router that gives each destination its own port (iroh logs "IPv4 address detected by QAD varies by destination") could only reach a direct path if the other side's router was lenient. It now keeps one UDP port per install, which lets hole punching try `<public address>:<that port>` and lets you forward the port on your router. See Settings → Connection → Direct connection port and docs/RELAY.md.
- **Transfers between different networks no longer sit at 0.** Bifrost now tries a direct path first and, if routers block it (common on mobile data), continues through an end-to-end encrypted relay after about 15 seconds, switching back to direct when possible. Existing installs move to this mode once; Direct only is still in Settings.
- Slow links no longer time out mid-block: a stream is only treated as stalled after 90 seconds with no data, and progress and speed now count bytes as they arrive.
- Busy slow connections no longer drop about once a minute with "The sender stopped responding": a stream waiting behind its siblings now only times out if nothing at all arrives from the sender. This also fixes reconnects with low sender upload limits.
- On phones, no page can be scrolled sideways any more (Overview, Transfers and Settings were wider than the screen on small phones).
- Updated the `rand` dependency to 0.10.
- Pausing early in a download no longer starts it over on resume.
- On Android, the keyboard no longer opens and closes repeatedly in dialogs.

## 0.1.0

First public version.

- Direct, end-to-end encrypted transfers between Windows and Android over QUIC with NAT hole punching.
- Shared folders, invitations with expiry and use limits, 12-character short codes, device approval and revocation.
- Remote folder browsing, file and folder downloads, pause, resume, retry and cancel.
- Crash-safe progress, whole-file verification, source change detection.
- Direct-only mode by default, with optional relay fallback.
- Windows tray and autostart; Android foreground service for screen-off transfers.

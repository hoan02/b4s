# Desktop troubleshooting and diagnostics

This guide covers the current desktop BLE flow. B4S controls earbuds through
their Bluetooth LE control service; a device connected as a Windows audio
endpoint is not necessarily controllable by B4S.

## Scanning and connecting

1. Confirm Bluetooth is enabled in the operating system and the adapter is
   available to other BLE applications.
2. Put the earbuds in their discoverable state, then use **Scan** in B4S.
3. If the earbuds appear but controls are unavailable, check their support level
   in the app and [model catalog](model-catalog.md). Recognition alone does not
   enable all controls. BP1 Ultra has an experimental BLE/789C connection and
   battery/feature profile. Enable Experimental mode for its reviewed controls;
   EQ/SoundFit remain unavailable.
4. If a saved device is supported, enable **Reconnect automatically** in
   Settings to perform one scan of up to 12 seconds at app startup. This option
   is off by default. Use manual scan if the device is not found.

Restart Bluetooth or the app after changing the adapter state. If the earbuds
are connected to another phone, disconnect them there and place them back into
their discoverable state before scanning again.

### Two entries for one earbud and a failed connection

Windows commonly lists the same earbuds as more than one BLE entry (an audio
endpoint and an LE control entry), and some earbuds also advertise each bud
separately. B4S can only control the entry that exposes the reviewed control
service, so connecting to the wrong entry fails.

- The scan list marks the entry that advertises the reviewed control service with
  a **Control** tag and sorts it first. Try that entry first.
- If both entries look identical, try the other one. The app shows a tip when two
  entries share a name.
- Run `bun run tauri:dev` to see the Rust log in the terminal. On each connect
  attempt it prints the selected entry name/address/advertised services and, after
  service discovery, the exact services and characteristics that entry exposes.
  A connection to the audio entry typically reports "Reviewed control service is
  missing on this entry".
- A model shown **without** a verified/experimental tag is scan-only. BP1 Ultra
  now has an experimental BLE/789C profile based on Windows hardware observations.
  It reports initial battery values on subscribe. Enable Experimental mode for
  battery refresh/polling and the reviewed ANC, game, spatial, bass, LDAC,
  hearing and gesture controls. EQ/SoundFit remain unavailable. Firmware
  scope is unknown. See [transport evidence](protocol/bp1-ultra-ble.md).

Collect the terminal log around the failed attempt, the exact on-screen error, and
both entry names before reporting.

### Linux and the shared Bluetooth link

On Linux, B4S attaches to the BlueZ link the earbuds already use instead of
tearing it down. Connecting therefore does not interrupt audio, and **Disconnect**
in B4S only detaches the control session; the earbuds stay connected to the
system. Use the system Bluetooth settings to disconnect them from the computer.

BlueZ reports the audio and control profiles as a single device, and
`Device1.Disconnect` closes all of them, so B4S never disconnects that shared
link itself. Windows and macOS behavior is unchanged.

## Startup and the system tray

The window-state plugin restores only the main window's position. B4S keeps its
fixed window size and opens visibly rather than restoring a hidden/minimized state.

Desktop preferences, remembered earbuds, custom EQ presets, theme and locale are
stored in `settings.json` in Tauri's app data directory. Startup waits for this
store before loading preference consumers and rendering the interface. Existing
`localStorage` settings are imported on the first launch; the old entries remain
as a backup and are not imported again when a native snapshot already exists.
Browser preview continues to use `localStorage`.

A temporary `b4s.store.pending.v1` entry is retained in `localStorage` until native
saving completes. If saving fails, the next launch replays this recovery journal.
Unreadable or corrupt configuration files stop startup with an error instead of
being silently overwritten. Back up the original file before attempting recovery.

**Start B4S at sign-in** and **Reconnect automatically** are separate settings;
both are off by default. Closing the main window hides the app to the system
tray when tray setup is available. Choose **Quit B4S** in the tray menu to exit
and let the app make bounded best-effort cleanup of scanning, find-earbuds, and
the BLE connection.

## Reporting a problem

Rust logs and frontend console messages are written by `tauri-plugin-log` to
the platform's Tauri app log directory, with the file prefix `b4s`. Each file
rotates at approximately 5 MB and up to three rotated files are retained.
Unhandled frontend errors and promise rejections are recorded too. Browser
preview keeps ordinary console output without native logging.

Launching B4S again restores and focuses the existing window, including when
it was hidden in the tray or minimized. It does not start another BLE runtime.

B4S does not currently provide a diagnostic bundle or upload diagnostic data.
When reporting an issue, include only the details needed to reproduce it:

- B4S version, operating system version, and Bluetooth adapter model.
- Earbud model as shown in B4S, firmware version if known, and the support level
  shown by the app.
- The steps taken, the control used, and the visible error or unexpected state.
- Whether scanning, manual connection, or opt-in reconnect was used.

Do not attach account data, personal device identifiers, private signing keys,
firmware files, official APKs, or copyrighted decompiled source. See the
[capture guide](captures/README.md) before collecting Bluetooth traces; captures
may contain device identifiers and must be reviewed and redacted locally.

Find-earbuds can play a loud sound. Remove the earbuds before using that control.

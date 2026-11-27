# LocalSend: Android to Linux clipboard

This personal fork adds a quiet, trusted clipboard receiver to LocalSend's Rust CLI.
The Android app and the LocalSend wire protocol are unchanged.

**Everyday use:** Android Gallery -> Share -> LocalSend -> **Linux Clipboard**;
then press **Ctrl+V** in an appropriate Linux application. The Linux receiver runs
as a user service, without a window, terminal interface, or repeated approval.

## What is implemented

| Input | Linux clipboard offer |
| --- | --- |
| One PNG, JPEG, or WebP image | Normalized PNG pixels plus a reference to the original received file |
| Several files or pictures | One file-copy list containing the completed batch |
| Other single files | A reference to the original received file |

The destination application chooses the representation it understands. Image-aware
chat composers and editors can consume `image/png`; file managers can consume
`text/uri-list` or `x-special/gnome-copied-files`. The latter explicitly requests
copy, never cut. Filenames are not offered as ordinary clipboard text. EXIF
orientation is applied to the PNG representation while the original stays intact.

All files in a batch must finish successfully before the clipboard is replaced.
An interrupted, rejected, or failed transfer does not publish a new selection.
A single supported image must also pass image decoding and size checks; a batch
of several files is published as file references without decoding each image.
Completed files are retained even if clipboard publication fails.
The service never reads your existing clipboard, simulates keystrokes, pastes
automatically, or launches received files in an application.

## Requirements

- Linux with a running Wayland graphical session supporting data-control, such as
  Hyprland. This implementation does not provide an X11 backend.
- A systemd user manager for the supplied service installer.
- Android LocalSend with encryption enabled, on a reachable local network.
- The Rust version pinned by this checkout's `rust-toolchain.toml` to build.

The graphical session must export its current `WAYLAND_DISPLAY` to the user
service manager at each login and activate and stop `graphical-session.target`
with the desktop. The installer imports the display for the current session;
it does not configure the session launcher. A directly launched Hyprland session
or a custom launcher may need its own environment/target integration for automatic
startup and shutdown on later logins.

## Build and install once

From this fork's root directory:

```bash
cargo build --release --locked -p localsend-cli
bash support/linux/install-clipboard-service.sh
```

Run the installer in a terminal inside your normal desktop, **without sudo**.
It installs the executable to `~/.local/bin/localsend-clipboard`, installs the user
unit, and opens the interactive LocalSend receiver for initial pairing.

1. Keep LocalSend open on Android. In the Linux terminal press **D**, select the
   phone, and press **V** to display the verification text before transferring.
2. In Android LocalSend, inspect **Linux Clipboard -> Verify -> Text**. Compare
   its complete text with the text printed on Linux.
3. When they match, send one picture from Android to **Linux Clipboard**. Confirm
   that the incoming request prints the same verification text, then press **P**
   to accept and remember this phone.
4. After the transfer completes, press **Ctrl+C**. The installer then enables and
   starts the unattended service.
5. Send another image from Android and paste it on Linux.

The initial setup transfer is received by the normal interactive client; clipboard
delivery begins after the service starts. Do not run the regular Linux LocalSend
GUI and this service on the same port at the same time. The default is TCP/UDP
53317, and ordinary LocalSend LAN/firewall requirements still apply.

In Android, adding **Linux Clipboard** to Favorites makes it easier to select the
same receiver again. Its persistent certificate identity survives receiver
restarts. Its name or IP address is not used as proof of trust.

## Authentication and permission

Pairing is a one-time authorization to write this desktop clipboard. Each later
connection is still authenticated automatically using the peer's TLS client
certificate and the saved certificate fingerprint. The unattended listener:

- requires TLS and a certificate-proven fingerprint;
- accepts only fingerprints in its saved trust list;
- rejects unknown/anonymous senders, including preview-text requests, before
  any clipboard handling;
- exposes no browser transfer mode or plaintext fallback;
- keeps its own identity and trust list separate from the usual GUI/CLI profile.

The installer's isolated profile is
`~/.config/localsend-clipboard/localsend-cli/`. It contains `identity.pem`,
`config.toml`, and `paired-v2.json`. Keep `identity.pem` private. Reinstalling or
resetting Android LocalSend can change the phone's certificate, requiring another
pairing. A device with the same display name is not automatically trusted.

Received batches are placed in private per-transfer directories under
`~/.local/share/localsend-clipboard/inbox/`. Files stay available for later file
pastes and clipboard-history entries. They are not automatically deleted; removing
them makes old file-reference clipboard entries unusable. The PNG clipboard
representation is served by the running process until another copy replaces it.

## Service controls

```bash
systemctl --user status localsend-clipboard
systemctl --user stop localsend-clipboard       # pause receiving
systemctl --user start localsend-clipboard      # resume receiving
journalctl --user -u localsend-clipboard -f     # receive/copy errors and status
systemctl --user disable --now localsend-clipboard
```

To add or revoke a phone, rerun:

```bash
bash support/linux/install-clipboard-service.sh --pair
```

For a new phone, use the verified incoming request and **P**. To revoke an existing
phone, press **D** to open the device list, select it, and press **P** to unpair it.
Close the device list and exit setup with **Ctrl+C**. The service reloads the saved
trust list when restarted. If no devices remain, the installer disables and stops
the service. Run the installer with `--pair` again to authorize a phone and resume
receiving. An invalid trust file also leaves the service disabled until corrected.

For manual foreground operation without systemd:

```bash
XDG_CONFIG_HOME="$HOME/.config/localsend-clipboard" \
  ~/.local/bin/localsend-clipboard \
  --alias 'Linux Clipboard' \
  --destination "$HOME/.local/share/localsend-clipboard/inbox" \
  serve
```

The service belongs to the logged-in graphical session. It is not a root daemon
and does not provide a clipboard before desktop login. With the session integration
described above, it stops with the graphical session and restarts on failure.
Repeated startup failures eventually reach systemd's restart limit; fix the cause
shown in the journal, then run `systemctl --user reset-failed localsend-clipboard`
and start it again. Clipboard access still depends on a responsive Wayland compositor.

## Deliberate first-version boundaries

- A destination app must accept images or file-copy lists. Ctrl+V cannot make an
  arbitrary text-only field accept a picture.
- Multiple pictures form a file list, not a universal multi-image paste. Support
  in chat applications varies.
- GIF, HEIC, AVIF, and other unsupported formats are original-file copies rather
  than decoded PNG image pastes. Animated PNG/WebP image pastes represent one frame;
  the original file is preserved.
- Preview-text-only messages are rejected in service mode; ordinary file transfers
  are the purpose of this receiver.
- Clipboard publication happens after LocalSend's ordinary file-transfer result.
  The unchanged Android app confirms file delivery, not a separate clipboard-ready
  acknowledgment. Linux service logs distinguish clipboard errors from transfer
  errors.
- This version does not defer publication while the desktop is locked, restore
  clipboard contents after a service restart, or preserve a local copy made during
  an incoming transfer. A successful explicit send replaces the current clipboard.
- Received directory paths are flattened to safe filenames in the batch inbox;
  folder synchronization is outside this feature.

The receiver limits a request to 100 files and 512 MiB. Single-image decoding is
limited to 64 MiB encoded data, 16,384 pixels per axis, 32 megapixels, and 128 MiB
decoded/encoded buffers. Larger originals, including full 50 MP photos, remain
received files but do not replace the image clipboard. The unit adds a process
memory limit. The shared upstream
protocol implementation remains responsible for TLS, request parsing, and transfer
checksums; this fork is not a complete audit of that code.

## Verification

```bash
cargo test --locked -p localsend-cli
cargo test --locked -p localsend --features full --test v2_tls_pinning
cargo clippy --locked -p localsend-cli --no-deps
```

The implementation build passed 80 CLI unit tests, the read-only paired-count
integration test, and eight core TLS integration tests. The Linux release build,
installer shell syntax, and systemd unit syntax checks also passed. Clippy reports
six existing style warnings in the upstream receive/send code; none is in the new
service or clipboard module.

No live Android-to-Wayland session was available during implementation. The
automated checks do not establish compatibility with a particular compositor,
clipboard manager, or destination application. Before relying on the desktop
workflow, check it on the actual devices:

1. Send a PNG and a rotated JPEG; paste into the browser/chat/editor you use.
2. Paste the same single item into your file manager and verify the original file.
3. Send a batch and confirm the file list appears only when the batch finishes.
4. Cancel a transfer and confirm an existing clipboard selection stays intact.
5. Restart the service and send again without pairing.
6. Confirm a different, unpaired phone is rejected.
7. Try repeated paste with your clipboard manager running.

This branch is based on upstream LocalSend **v1.19.0**,
commit `44f48f18a5503c43873570ff489d27ff1983e198`.

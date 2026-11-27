#!/usr/bin/env bash
# Install this fork's receiver for the current graphical-session user.
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: install-clipboard-service.sh [--pair] [PATH_TO_LOCALSEND_CLI]

Installs the Linux Clipboard receiver as a systemd user service. On first
installation, opens the interactive receiver for one-time phone pairing.
Use --pair again to add or remove a trusted phone in that same profile.

Build first with: cargo build --release --locked -p localsend-cli
Run this installer in a terminal inside your Wayland desktop, without sudo.
EOF
}

pair_requested=false
if [[ ${1:-} == --help || ${1:-} == -h ]]; then
  usage
  exit 0
fi
if [[ ${1:-} == --pair ]]; then
  pair_requested=true
  shift
fi
if (( $# > 1 )); then
  usage >&2
  exit 2
fi
if (( EUID == 0 )); then
  printf '%s\n' 'Run this installer as your desktop user, without sudo.' >&2
  exit 1
fi
if [[ -z ${WAYLAND_DISPLAY:-} ]]; then
  printf '%s\n' 'Run this installer in a terminal inside your Wayland desktop.' >&2
  exit 1
fi

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source_binary=${1:-"$script_dir/../../target/release/localsend-cli"}
if [[ ! -x $source_binary ]]; then
  printf 'Executable not found: %s\nBuild first with cargo build --release --locked -p localsend-cli.\n' "$source_binary" >&2
  exit 1
fi
case "$("$source_binary" --help)" in
  *serve*) ;;
  *) printf '%s\n' "This binary does not include the fork's serve command." >&2; exit 1 ;;
esac
systemctl --user show-environment >/dev/null

bin_dir="$HOME/.local/bin"
unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
profile_root="$HOME/.config/localsend-clipboard"
inbox="$HOME/.local/share/localsend-clipboard/inbox"
installed_binary="$bin_dir/localsend-clipboard"

install -d -m 755 -- "$bin_dir" "$unit_dir"
install -d -m 700 -- "$profile_root" "$HOME/.local/share/localsend-clipboard" "$inbox"
systemctl --user stop localsend-clipboard.service 2>/dev/null || true

# Replace atomically: the previous executable may still have a mapped inode.
staged_binary=$(mktemp -- "$bin_dir/.localsend-clipboard.XXXXXX")
trap 'rm -f -- "$staged_binary"' EXIT
install -m 755 -- "$source_binary" "$staged_binary"
mv -f -- "$staged_binary" "$installed_binary"
install -m 644 -- "$script_dir/localsend-clipboard.service" "$unit_dir/localsend-clipboard.service"
systemctl --user daemon-reload
systemctl --user import-environment WAYLAND_DISPLAY

# Let the receiver parse its own trust-file schema. File size is insufficient:
# revoking the final device leaves a valid, nonempty JSON file with zero devices.
refresh_paired_count() {
  if ! trusted_count=$(XDG_CONFIG_HOME="$profile_root" "$installed_binary" paired-count); then
    systemctl --user disable --now localsend-clipboard.service
    printf '%s\n' 'Could not validate the saved trust list. The receiver is disabled; fix the reported error and rerun this installer.' >&2
    return 1
  fi
  case "$trusted_count" in
    ''|*[!0-9]*)
      systemctl --user disable --now localsend-clipboard.service
      printf '%s\n' 'The receiver returned an invalid paired-device count. The service is disabled.' >&2
      return 1
      ;;
  esac
}

refresh_paired_count
if [[ $pair_requested == true || $trusted_count == 0 ]]; then
  cat <<'EOF'

One-time pairing:
1. Keep LocalSend open on Android. Here press D, select the phone, and press V.
2. On Android, open "Linux Clipboard" -> Verify -> Text. Compare that complete
   text with the text shown here before starting a transfer.
3. Send one picture to "Linux Clipboard". When the authenticated request
   appears here, confirm the verification text is unchanged, then press P.
4. After the transfer finishes, press Ctrl+C to leave setup.

Trusting a phone in this profile permits it to replace your clipboard by
sending files. To revoke a phone later, press D, select it, and press P.
Close the regular Linux LocalSend app first if it uses the same port.

EOF
  XDG_CONFIG_HOME="$profile_root" "$installed_binary" \
    --alias 'Linux Clipboard' --destination "$inbox"
fi

refresh_paired_count
if [[ $trusted_count == 0 ]]; then
  systemctl --user disable --now localsend-clipboard.service
  printf '%s\n' 'No devices are paired. The clipboard receiver is disabled and stopped. Rerun this installer with --pair to authorize a phone.'
  exit 0
fi
systemctl --user enable --now localsend-clipboard.service
cat <<'EOF'

Linux Clipboard is installed and enabled for your graphical session.
Send from Android: Share -> LocalSend -> Linux Clipboard, then paste on Linux.

Status: systemctl --user status localsend-clipboard
Logs:   journalctl --user -u localsend-clipboard -f
Pause:  systemctl --user stop localsend-clipboard
EOF

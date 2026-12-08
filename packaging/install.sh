#!/bin/sh
# Synche per-user service installer (systemd user unit on Linux, LaunchAgent
# on macOS). POSIX sh, idempotent, never uses sudo or system paths.
set -eu

usage() {
    cat <<'EOF'
usage: install.sh [--uninstall] [BINARY]

Installs Synche as a per-user service and the binary to ~/.local/bin/synche.

  BINARY        path to the synche binary to install (default: ./synche)
  --uninstall   stop and disable the service, remove the unit/plist and the
                binary; config, data and synced folders are kept
  --help        show this help
EOF
}

die() {
    echo "install.sh: $*" >&2
    exit 1
}

summary() {
    echo "Synche installed."
    echo "  binary:  $bin_path"
    if [ "$os" = linux ]; then
        echo "  service: synche.service (systemd user unit at $unit_path)"
    else
        echo "  service: dev.synche (LaunchAgent at $agents_dir/dev.synche.plist)"
    fi
    echo
    echo "Web GUI:  http://127.0.0.1:42880"
    echo "Sign in:  run \`synche open\` (add $bin_dir to your PATH if needed)"
    echo "Logs:"
    if [ "$os" = linux ]; then
        echo "  journalctl --user -u synche"
        echo "  $data_dir/logs (Synche's own daily logs)"
    else
        echo "  $log_dir/synche.out.log and synche.err.log (service stdout/stderr)"
        echo "  $data_dir/logs (Synche's own daily logs)"
    fi
}

install_binary() {
    [ -f "$binary" ] || die "binary not found: $binary"
    mkdir -p "$bin_dir"
    tmp=$bin_dir/.synche.install.$$
    trap 'rm -f "$tmp"' EXIT
    cp "$binary" "$tmp"
    chmod 0755 "$tmp"
    if ! "$tmp" --version >/dev/null 2>&1; then
        die "$binary is not a runnable synche binary (wrong architecture?)"
    fi
    mv -f "$tmp" "$bin_path"
}

install_linux() {
    command -v systemctl >/dev/null 2>&1 \
        || die "systemctl not found; a systemd user session is required"
    [ -f "$script_dir/systemd/synche.service" ] \
        || die "missing $script_dir/systemd/synche.service (run from a Synche checkout)"
    unit_dir=$config_dir/systemd/user
    unit_path=$unit_dir/synche.service
    install_binary
    mkdir -p "$unit_dir"
    cp "$script_dir/systemd/synche.service" "$unit_path"
    systemctl --user daemon-reload \
        || die "could not reach the systemd user manager (try: loginctl enable-linger $USER)"
    systemctl --user enable --quiet synche.service
    systemctl --user restart synche.service
}

install_macos() {
    command -v launchctl >/dev/null 2>&1 || die "launchctl not found"
    [ -f "$script_dir/launchd/dev.synche.plist" ] \
        || die "missing $script_dir/launchd/dev.synche.plist (run from a Synche checkout)"
    agents_dir=$HOME/Library/LaunchAgents
    log_dir=$HOME/Library/Logs/Synche
    install_binary
    mkdir -p "$agents_dir" "$log_dir"
    sed -e "s|__SYNCHE_BIN__|$bin_path|g" \
        -e "s|__SYNCHE_LOG_DIR__|$log_dir|g" \
        "$script_dir/launchd/dev.synche.plist" > "$agents_dir/dev.synche.plist"
    uid=$(id -u)
    launchctl bootout "gui/$uid/dev.synche" >/dev/null 2>&1 || true
    launchctl bootstrap "gui/$uid" "$agents_dir/dev.synche.plist"
}

uninstall() {
    if [ "$os" = linux ]; then
        if command -v systemctl >/dev/null 2>&1; then
            systemctl --user disable --now --quiet synche.service 2>/dev/null || true
            rm -f "$config_dir/systemd/user/synche.service"
            systemctl --user daemon-reload 2>/dev/null || true
        fi
        echo "Synche service and binary removed."
        echo "Kept (delete manually if you want):"
        echo "  $config_dir/synche (config.toml)"
        echo "  $data_dir (identity, API token, sync store, logs)"
        echo "  synced folders (home_path, default $HOME/Synche)"
    else
        launchctl bootout "gui/$(id -u)/dev.synche" >/dev/null 2>&1 || true
        rm -f "$HOME/Library/LaunchAgents/dev.synche.plist"
        echo "Synche service and binary removed."
        echo "Kept (delete manually if you want):"
        echo "  $data_dir (config.toml, identity, API token, sync store, logs)"
        echo "  $HOME/Library/Logs/Synche (service stdout/stderr)"
        echo "  synced folders (home_path, default $HOME/Synche)"
    fi
    rm -f "$bin_path"
}

binary=
uninstall_flag=0
for arg in "$@"; do
    case $arg in
        --uninstall) uninstall_flag=1 ;;
        --help|-h) usage; exit 0 ;;
        -*) usage >&2; exit 2 ;;
        *) [ -z "$binary" ] || { usage >&2; exit 2; }; binary=$arg ;;
    esac
done
[ -n "$binary" ] || binary=./synche

case $(uname -s) in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) die "unsupported platform: $(uname -s) (on Windows run synche.exe manually, see docs/INSTALL.md)" ;;
esac

[ -n "${HOME:-}" ] || die "HOME is not set"
script_dir=$(unset CDPATH; cd -P "$(dirname "$0")" && pwd)
bin_dir=$HOME/.local/bin
bin_path=$bin_dir/synche

if [ "$os" = linux ]; then
    config_dir=${XDG_CONFIG_HOME:-$HOME/.config}
    data_dir=${XDG_DATA_HOME:-$HOME/.local/share}/synche
else
    data_dir=$HOME/Library/Application Support/synche
fi

if [ "$uninstall_flag" -eq 1 ]; then
    uninstall
else
    if [ "$os" = linux ]; then
        install_linux
    else
        install_macos
    fi
    summary
fi

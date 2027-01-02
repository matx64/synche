#!/bin/sh
set -eu

usage() {
    cat <<'EOF'
usage: install.sh [--uninstall] [BINARY]

Installs Synche as a per-user service and the binary to ~/.local/bin/synche.
Run it again, or run `synche update`, to update.

  BINARY        path to a synche binary to install; without it, the latest
                release is downloaded and its checksum verified
  --uninstall   stop and disable the service, remove the unit/plist and the
                binary; config, data and synced folders are kept
  --help        show this help

environment:
  SYNCHE_VERSION        release to install, for example 0.1.0 (default: latest)
  SYNCHE_DOWNLOAD_URL   where to download from (default:
                        the release on https://github.com/matx64/synche)
EOF
}

die() {
    echo "install.sh: $*" >&2
    exit 1
}

cleanup() {
    [ -z "$tmp_bin" ] || rm -f "$tmp_bin"
    [ -z "$tmp_dir" ] || rm -rf "$tmp_dir"
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1"
    else
        shasum -a 256 "$1"
    fi | cut -d ' ' -f 1
}

fetch() {
    curl -fL "$2" --retry 3 -o "$tmp_dir/$1" "$download_url/$1" \
        || die "could not download $download_url/$1"
}

download() {
    command -v curl >/dev/null 2>&1 || die "curl not found"
    case $(uname -m) in
        x86_64|amd64) arch=x86_64 ;;
        aarch64|arm64) arch=aarch64 ;;
        *) die "no release for $(uname -m); build from source: https://github.com/matx64/synche/blob/main/CONTRIBUTING.md" ;;
    esac
    archive=synche-$os-$arch.tar.gz
    tmp_dir=$(mktemp -d)
    echo "Downloading $archive"
    fetch "$archive.sha256" -sS
    if [ -t 2 ]; then
        fetch "$archive" --progress-bar
    else
        fetch "$archive" -sS
    fi
    expected=$(cut -d ' ' -f 1 "$tmp_dir/$archive.sha256")
    [ -n "$expected" ] && [ "$(sha256_of "$tmp_dir/$archive")" = "$expected" ] \
        || die "checksum mismatch for $archive"
    mkdir "$tmp_dir/release"
    tar -xzf "$tmp_dir/$archive" -C "$tmp_dir/release" --strip-components 1
    binary=$tmp_dir/release/synche
    script_dir=$tmp_dir/release/packaging
}

summary() {
    echo
    version=$("$bin_path" --version)
    if [ -n "$previous" ] && [ "$previous" != "$version" ]; then
        echo "$version installed (was ${previous#synche })."
    else
        echo "$version installed."
    fi
    echo "  binary:   $bin_path"
    if [ "$service" -eq 0 ]; then
        echo "  service:  none (no systemd user session here); start Synche with \`$command_name\`, or restart it if it is running"
    elif [ "$os" = linux ]; then
        echo "  service:  synche.service (starts at login)"
        echo "  output:   journalctl --user -u synche"
    else
        echo "  service:  dev.synche (starts at login)"
        echo "  output:   $log_dir"
    fi
    echo "  logs:     $data_dir/logs"
    echo "  web GUI:  http://127.0.0.1:42880"
    first=$(command -v synche 2>/dev/null || true)
    if [ "$on_path" -eq 0 ]; then
        path_hint
    elif [ -n "$first" ] && [ "$(cd -P "$(dirname "$first")" && pwd)" != "$(cd -P "$bin_dir" && pwd)" ]; then
        echo
        echo "Another synche at $first comes first on your PATH. Remove it, or run $bin_path."
    fi
}

path_hint() {
    line='export PATH="$HOME/.local/bin:$PATH"'
    echo
    shell=${SHELL:-}
    case $os:${shell##*/} in
        *:zsh) hint="echo '$line' >> \"\${ZDOTDIR:-\$HOME}/.zshrc\"" ;;
        linux:bash) hint="echo '$line' >> ~/.bashrc" ;;
        *:fish) hint="fish_add_path ~/.local/bin" ;;
        *)
            echo "$bin_dir is not on your PATH. Add this line to your shell profile:"
            echo "  $line"
            return
            ;;
    esac
    echo "$bin_dir is not on your PATH. Run this, then open a new terminal:"
    echo "  $hint"
}

has_browser() {
    [ -t 1 ] && [ -z "${SSH_CONNECTION:-}" ] || return 1
    [ "$os" = macos ] || [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]
}

sign_in() {
    echo
    if [ "$service" -eq 1 ] && [ "$updating" -eq 0 ] && has_browser; then
        echo "Opening the web GUI."
        tries=0
        while [ "$tries" -lt 15 ]; do
            if "$bin_path" open 2>/dev/null; then
                return
            fi
            tries=$((tries + 1))
            sleep 1
        done
        echo "Synche did not answer yet."
    fi
    echo "Open the web GUI:        $command_name open"
    echo "Without a browser here:  $command_name open --paste"
}

install_binary() {
    [ -f "$binary" ] || die "binary not found: $binary"
    mkdir -p "$bin_dir"
    tmp_bin=$bin_dir/.synche.install.$$
    cp "$binary" "$tmp_bin"
    chmod 0755 "$tmp_bin"
    if ! "$tmp_bin" --version >/dev/null; then
        die "$binary does not run on this system (Linux releases need glibc 2.31 or newer)"
    fi
    mv -f "$tmp_bin" "$bin_path"
}

install_linux() {
    if ! systemctl --user show-environment >/dev/null 2>&1; then
        service=0
        install_binary
        return
    fi
    [ -f "$script_dir/systemd/synche.service" ] \
        || die "missing $script_dir/systemd/synche.service (run from a Synche checkout)"
    unit_dir=$config_dir/systemd/user
    unit_path=$unit_dir/synche.service
    ! systemctl --user is-active --quiet synche.service || updating=1
    install_binary
    mkdir -p "$unit_dir"
    cp "$script_dir/systemd/synche.service" "$unit_path"
    systemctl --user daemon-reload
    systemctl --user enable --quiet synche.service
    systemctl --user restart synche.service
    sleep 1
    systemctl --user is-active --quiet synche.service \
        || die "the service does not stay up; see: journalctl --user -u synche"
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
    if launchctl bootout "gui/$uid/dev.synche" >/dev/null 2>&1; then
        updating=1
    fi
    tries=0
    until launchctl bootstrap "gui/$uid" "$agents_dir/dev.synche.plist" 2>/dev/null; do
        tries=$((tries + 1))
        [ "$tries" -lt 10 ] || die "launchctl could not start dev.synche"
        sleep 1
    done
}

uninstall() {
    if [ "$os" = linux ]; then
        if command -v systemctl >/dev/null 2>&1; then
            systemctl --user disable --now --quiet synche.service 2>/dev/null || true
            rm -f "$config_dir/systemd/user/synche.service"
            systemctl --user daemon-reload 2>/dev/null || service=0
        else
            service=0
        fi
        echo "Synche service and binary removed."
        [ "$service" -eq 1 ] || echo "If Synche is still running in a terminal, stop it there."
        echo "Kept (delete manually if you want):"
        echo "  $config_dir/synche (config.toml)"
        echo "  $data_dir (identity, API token, sync store, logs)"
        echo "  synced folders, wherever they are (new ones go to $HOME/Synche by default)"
    else
        launchctl bootout "gui/$(id -u)/dev.synche" >/dev/null 2>&1 || true
        rm -f "$HOME/Library/LaunchAgents/dev.synche.plist"
        echo "Synche service and binary removed."
        echo "Kept (delete manually if you want):"
        echo "  $data_dir (config.toml, identity, API token, sync store, logs)"
        echo "  $HOME/Library/Logs/Synche (service stdout/stderr)"
        echo "  synced folders, wherever they are (new ones go to $HOME/Synche by default)"
    fi
    rm -f "$bin_path"
}

main() {
    binary=
    uninstall_flag=0
    updating=0
    service=1
    tmp_bin=
    tmp_dir=
    releases=https://github.com/matx64/synche/releases
    if [ -n "${SYNCHE_VERSION:-}" ]; then
        release_url=$releases/download/v${SYNCHE_VERSION#v}
    else
        release_url=$releases/latest/download
    fi
    download_url=${SYNCHE_DOWNLOAD_URL:-$release_url}
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM
    for arg in "$@"; do
        case $arg in
            --uninstall) uninstall_flag=1 ;;
            --help|-h) usage; exit 0 ;;
            -*) usage >&2; exit 2 ;;
            *) [ -z "$binary" ] || { usage >&2; exit 2; }; binary=$arg ;;
        esac
    done
    case $(uname -s) in
        Linux) os=linux ;;
        Darwin) os=macos ;;
        *) die "unsupported platform: $(uname -s) (on Windows use install.ps1)" ;;
    esac

    [ -n "${HOME:-}" ] || die "HOME is not set"
    script_dir=$(unset CDPATH; cd -P "$(dirname "$0")" && pwd)
    bin_dir=$HOME/.local/bin
    bin_path=$bin_dir/synche
    case ":$PATH:" in
        *":$bin_dir:"*) on_path=1 ;;
        *) on_path=0 ;;
    esac
    command_name=synche
    if [ "$on_path" -eq 0 ] || [ "$(command -v synche || echo "$bin_path")" != "$bin_path" ]; then
        command_name=$bin_path
    fi
    previous=$("$bin_path" --version 2>/dev/null || true)

    if [ "$os" = linux ]; then
        config_dir=${XDG_CONFIG_HOME:-$HOME/.config}
        data_dir=${XDG_DATA_HOME:-$HOME/.local/share}/synche
    else
        data_dir="$HOME/Library/Application Support/synche"
    fi

    if [ "$uninstall_flag" -eq 1 ]; then
        uninstall
    else
        [ -n "$binary" ] || download
        if [ "$os" = linux ]; then
            install_linux
        else
            install_macos
        fi
        summary
        sign_in
    fi
}

main "$@"

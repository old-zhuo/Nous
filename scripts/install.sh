#!/usr/bin/env bash
# Run from an extracted GNU Desktop release. Never touch NOUS_HOME or PATH.
set -euo pipefail
cd -- "$(dirname -- "$0")"
id=local.nous.App
prefix=$HOME/.local
share=${XDG_DATA_HOME:-$prefix/share}
if [[ ${1:-} == --system ]]; then
    prefix=/usr/local
    share=$prefix/share
    shift
fi
apps=$share/applications
theme=$share/icons/hicolor
bin=$prefix/lib/$id
entry=$apps/$id.desktop
escape_exec() {
    printf '%s' "$1" | sed 's/[\\"`$]/\\&/g; s/\\/\\\\/g; s/%/%%/g'
}
render_entry() {
    local line
    while IFS= read -r line; do
        case $line in
            Exec=*) printf 'Exec="%s"\n' "$2" ;;
            Icon=*|StartupWMClass=*) printf '%s=%s\n' "${line%%=*}" "$1" ;;
            *) printf '%s\n' "$line" ;;
        esac
    done < "$id.desktop"
}
sizes=(512)
case ${1:-install} in
    install)
        if [[ -e $bin && ! -f $bin/.nous-install ]]; then
            echo "Refusing to overwrite unmanaged $bin" >&2
            exit 1
        fi
        [[ -x nous && -x nous-desktop && $bin == /* && $share == /* ]]
        install -d "$bin" "$apps"
        touch "$bin/.nous-install"
        for exe in nous nous-desktop; do
            install -m755 "$exe" "$bin/$exe.new"
            mv -fT "$bin/$exe.new" "$bin/$exe"
        done
        for n in "${sizes[@]}"; do
            src=assets/nous.png
            install -Dm644 "$src" "$theme/${n}x$n/apps/$id.png"
        done
        install -Dm644 assets/nous.svg "$theme/scalable/apps/$id.svg"
        # Desktop Entry string escaping is applied before Exec argument parsing.
        path=$(escape_exec "$bin/nous-desktop")
        render_entry "$id" "$path" > "$entry"
        chmod 644 "$entry"
        ;;
    uninstall)
        [[ -f $bin/.nous-install ]] || exit 0
        rm -f "$entry" "$theme/scalable/apps/$id.svg"
        for n in "${sizes[@]}"; do rm -f "$theme/${n}x$n/apps/$id.png"; done
        rm -f "$bin"/{nous,nous-desktop,.nous-install}
        rmdir --ignore-fail-on-non-empty "$bin"
        ;;
    *) echo 'Usage: bash install.sh [--system] [install|uninstall]' >&2; exit 2 ;;
esac
if command -v update-desktop-database >/dev/null; then update-desktop-database "$apps"; fi
if command -v gtk-update-icon-cache >/dev/null; then gtk-update-icon-cache -qtf "$theme"; fi

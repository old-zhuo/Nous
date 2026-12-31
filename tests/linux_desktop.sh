#!/usr/bin/env bash
set -euo pipefail
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
export HOME="$root/test user" XDG_DATA_HOME="$root/test user/.local/share"
id=local.nous.App
apps=$XDG_DATA_HOME/applications
entry=$apps/$id.desktop
bin=$HOME/.local/lib/$id
mkdir -p "$apps" "$root/test package"
tar xzf "$1" -C "$root/test package"
cd "$root/test package"
desktop-file-validate "$id.desktop"
printf '%s\n' '[Desktop Entry]' Name=Unrelated Type=Application Exec=true > "$apps/unrelated.desktop"
bash install.sh
bash install.sh
desktop-file-validate "$entry"
grep -Fx "Exec=\"$bin/nous-desktop\"" "$entry"
grep -Fx "Icon=$id" "$entry"
grep -Fx "StartupWMClass=$id" "$entry"
cmp nous "$bin/nous"
cmp nous-desktop "$bin/nous-desktop"
theme=$XDG_DATA_HOME/icons/hicolor
cmp assets/nous.png "$theme/512x512/apps/$id.png"
cmp assets/nous.svg "$theme/scalable/apps/$id.svg"
xvfb-run -a /usr/bin/python3 - "$id" "$entry" "$bin" <<'PY'
import sys
import gi
gi.require_version('Gtk', '3.0')
from gi.repository import Gio, GLib, Gtk

app_id, entry, directory = sys.argv[1:]
app = Gio.DesktopAppInfo.new(app_id + '.desktop')
assert app.get_filename() == entry and app.should_show()
assert GLib.shell_parse_argv(app.get_commandline())[1] == [directory + '/nous-desktop']
theme = Gtk.IconTheme.get_default()
for size in (16, 48, 128, 512):
    icon = theme.lookup_icon(app_id, size, 0)
    assert icon and app_id in icon.get_filename()
    assert icon.load_icon().get_width() > 0
PY
bash install.sh uninstall
bash install.sh uninstall
test ! -e "$entry" && test ! -e "$bin" || exit 1
test -z "$(find "$theme" -name "$id.*")"
grep -Fx Name=Unrelated "$apps/unrelated.desktop"

# Modified for Nous.

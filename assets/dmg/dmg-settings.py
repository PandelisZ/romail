# dmgbuild settings for the Romail installer disk image.
#
#   dmgbuild -s assets/dmg/dmg-settings.py -D app=<path>/Romail.app \
#       -D assets=<repo>/assets/dmg "Romail <version>" Romail-<version>.dmg
#
# The window is 660x440 points; background.tiff holds the 1x and 2x art
# (assets/dmg/background-source.webp, generated with assets/scripts/generate.sh
# from background-prompt.txt). The app sits in the left clear area, the
# Applications link in the right one, either side of the glass chevron.
import os.path

app = defines["app"]  # noqa: F821 (provided by dmgbuild)
here = defines["assets"]  # noqa: F821 (dmgbuild executes this file without __file__)
app_name = os.path.basename(app)

format = "UDZO"
filesystem = "HFS+"
files = [app]
symlinks = {"Applications": "/Applications"}
icon = os.path.join(app, "Contents", "Resources", "Romail.icns")
if not os.path.exists(icon):
    icon = None

background = os.path.join(here, "background.tiff")
window_rect = ((200, 160), (660, 440))
default_view = "icon-view"
show_status_bar = False
show_tab_view = False
show_toolbar = False
show_pathbar = False
show_sidebar = False
show_icon_preview = False
include_icon_view_settings = True
icon_size = 112
text_size = 13
arrange_by = None
icon_locations = {
    app_name: (165, 214),
    "Applications": (495, 214),
}
hide_extensions = [app_name]

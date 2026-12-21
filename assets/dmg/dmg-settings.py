# dmgbuild settings for the RumoMail installer disk image.
#
#   dmgbuild -s assets/dmg/dmg-settings.py -D app=<path>/RumoMail.app \
#       -D assets=<repo>/assets/dmg "RumoMail <version>" RumoMail-<version>.dmg
#
# The window is 660x440 points; background.tiff holds the 1x and 2x art.
# Run node assets/dmg/installer.mjs (after npm ci in assets/) to regenerate both scales.
# Finder draws the app and Applications icons either side of the paper plane.
import os.path

app = defines["app"]  # noqa: F821 (provided by dmgbuild)
here = defines["assets"]  # noqa: F821 (dmgbuild executes this file without __file__)
app_name = os.path.basename(app)

format = "UDZO"
filesystem = "HFS+"
files = [app]
symlinks = {"Applications": "/Applications"}
icon = os.path.join(app, "Contents", "Resources", "RumoMail.icns")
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
# Let Finder handle .app extensions. Setting hide_extensions adds FinderInfo
# to the signed bundle and breaks strict code signature checks after packaging.

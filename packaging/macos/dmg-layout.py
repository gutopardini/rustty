"""Finder layout for the Rustty drag-to-install disk image."""

format = "UDZO"
files = [defines["app"]]
symlinks = {"Applications": "/Applications"}
background = defines["artwork"]

# Coordinates are in Finder points, aligned with the artwork.
# Finder's window chrome occupies part of this rectangle above and below the artwork.
window_rect = ((160, 160), (640, 412))
default_view = "icon-view"
icon_locations = {"Rustty.app": (168, 210), "Applications": (472, 210)}
icon_size = 100
text_size = 14

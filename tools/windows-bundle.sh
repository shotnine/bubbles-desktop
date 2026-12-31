#!/usr/bin/env bash
# Puts bubbles.exe and all it needs into dist/Bubbles, and that into a zip.
# Run in an MSYS2 UCRT64 shell after `cargo build --release`.
set -euo pipefail
cd "$(dirname "$0")/.."
from=${MINGW_PREFIX:?run this in an MSYS2 UCRT64 shell}
to=$PWD/dist/Bubbles
rm -rf dist
mkdir -p "$to"/lib/gstreamer-1.0 "$to"/libexec/gstreamer-1.0 "$to"/share/{icons,glib-2.0/schemas}
cp target/release/bubbles.exe "$from"/bin/{gdbus,ffmpeg}.exe LICENSE "$to"

# What plays, records and shows sound and video.
for plugin in app audioconvert audiofx audiomixer audioparsers audiorate audioresample audiotestsrc autodetect \
    avi coreelements d3d d3d11 d3d12 gio isomp4 jpeg level libav matroska mediafoundation mpegtsdemux multifile ogg \
    openh264 opengl opus opusparse pbtypes playback png rtp rtpmanager soup soundtouch subparse typefindfunctions \
    videoconvertscale videofilter videoparsersbad videorate videotestsrc volume vorbis vpx wasapi wasapi2 wavenc \
    wavparse webrtcdsp audiobuffersplit fdkaac; do
  file=$from/lib/gstreamer-1.0/libgst$plugin.dll
  if [ -e "$file" ]; then cp "$file" "$to/lib/gstreamer-1.0/"; else echo "no plugin $plugin"; fi
done
cp "$from"/libexec/gstreamer-1.0/gst-plugin-scanner.exe "$to/libexec/gstreamer-1.0/"
cp -r "$from"/lib/gdk-pixbuf-2.0 "$to/lib/"
find "$to/lib" -name '*.a' -delete

cp "$from"/share/glib-2.0/schemas/org.gtk.* "$to/share/glib-2.0/schemas/"
glib-compile-schemas "$to/share/glib-2.0/schemas"
cp -r "$from"/share/icons/{Adwaita,hicolor} assets/icons/hicolor "$to/share/icons/"
rm -rf "$to"/share/icons/Adwaita/cursors
# A list made before our icons came would hide them.
find "$to/share/icons" -name icon-theme.cache -delete
strip "$to/bubbles.exe"

# Every library those ask for, as long as it isn't part of Windows.
while
  missing=$(find "$to" -name '*.dll' -o -name '*.exe' | xargs -d '\n' objdump -p | sed -n 's/^\s*DLL Name: //p' | sort -u |
    while read -r name; do
      if [ ! -e "$to/$name" ] && [ -e "$from/bin/$name" ]; then echo "$name"; fi
    done)
  [ -n "$missing" ]
do
  for name in $missing; do cp "$from/bin/$name" "$to/"; done
done
du -sh "$to"
cd dist && zip -qr9 Bubbles-Windows.zip Bubbles && ls -lh Bubbles-Windows.zip

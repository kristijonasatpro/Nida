#!/bin/bash
# Builds NidaAudio.driver and the program that plays the Mac's sound server to
# it (host_test.c) into the folder given, and runs the checks. It installs
# nothing and makes no sound.
#   macos/nida-audio/test.sh <folder to build into>
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="${1:?the folder to build into}"
mkdir -p "$OUT"
"$HERE/build.sh" "$OUT" >/dev/null
xcrun clang -O1 -g -std=c11 -Wall -Wextra -Werror -Wno-four-char-constants \
  -framework CoreAudio -framework CoreFoundation \
  -o "$OUT/nida-audio-host-test" "$HERE/host_test.c"
"$OUT/nida-audio-host-test" "$OUT/NidaAudio.driver"

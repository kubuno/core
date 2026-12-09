#!/usr/bin/env bash
# Build a Kubuno Android APK with the Java glue (KubunoActivity) inside.
#
#   bash <core>/mobile/android/kubuno-mobile-shell-android/java/build-apk.sh [cargo apk build arguments]
#
# Run it from the Android crate of the app (the demo shell, or a module's `kubuno-<id>-mobile-android`). A module
# repository has no core checkout: it commits a tiny wrapper (`mobile/android/build-apk.sh`) that finds this script in
# the shell crate cargo fetched (`cargo metadata`) and runs it. The script:
#   1. compiles java/com/kubuno/mobile/KubunoActivity.java to classes.dex (javac + d8),
#   2. runs `cargo apk build` with the arguments you give (cargo-apk cannot package Java),
#   3. adds classes.dex to each APK that build wrote, then zipaligns and signs it again.
# The manifest must name the glue as its activity and set has_code (see core/mobile/README.md, "Java glue").
#
# Needs a JDK 17+ (javac, keytool, apksigner) and the Android SDK with platform 34+ and build-tools 34+ (aapt, d8,
# zipalign, apksigner), found through JAVA_HOME / ANDROID_HOME. When unset they default to C:\Android\jdk-17 and
# C:\Android\sdk (Windows), or ~/Android/Sdk. Nothing is installed or run on a device: the script only builds.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) win=1; exe=".exe"; bat=".bat" ;;
  *) win=0; exe=""; bat="" ;;
esac
# Paths handed to Java tools: Windows paths when running under Git Bash.
native() { if [ "$win" = 1 ]; then cygpath -m "$1"; else printf '%s' "$1"; fi; }

if [ -z "${JAVA_HOME:-}" ]; then
  if [ "$win" = 1 ]; then JAVA_HOME=/c/Android/jdk-17; else JAVA_HOME="$(dirname "$(dirname "$(readlink -f "$(command -v javac)")")")"; fi
fi
if [ -z "${ANDROID_HOME:-}" ]; then
  if [ -n "${ANDROID_SDK_ROOT:-}" ]; then ANDROID_HOME="$ANDROID_SDK_ROOT"
  elif [ "$win" = 1 ]; then ANDROID_HOME=/c/Android/sdk
  else ANDROID_HOME="$HOME/Android/Sdk"; fi
fi
export JAVA_HOME ANDROID_HOME
[ -x "$JAVA_HOME/bin/javac$exe" ] || { echo "build-apk: no JDK at JAVA_HOME=$JAVA_HOME" >&2; exit 1; }

# The newest platform and build-tools installed.
platform="$(ls -d "$ANDROID_HOME"/platforms/android-* 2>/dev/null | sort -V | tail -n 1)"
tools="$(ls -d "$ANDROID_HOME"/build-tools/* 2>/dev/null | sort -V | tail -n 1)"
[ -f "$platform/android.jar" ] && [ -x "$tools/aapt$exe" ] || { echo "build-apk: no Android SDK platform / build-tools under ANDROID_HOME=$ANDROID_HOME" >&2; exit 1; }
export PATH="$JAVA_HOME/bin:$PATH"

# Where cargo writes the APKs: CARGO_TARGET_DIR, else the workspace's target directory (a crate of a workspace does
# not build into its own `target/`).
target="${CARGO_TARGET_DIR:-}"
if [ -z "$target" ]; then
  target="$(cargo metadata --format-version 1 --no-deps 2>/dev/null | grep -o '"target_directory":"[^"]*"' | head -n 1 \
    | sed 's/^"target_directory":"//; s/"$//; s/\\\\/\//g')"
  target="${target:-target}"
fi
work="$target/kubuno-java"
rm -rf "$work"; mkdir -p "$work/classes"

# 1. The glue as classes.dex (Java 8 bytecode, which d8 reads for any minSdk).
javac --release 8 -Xlint:-options -classpath "$(native "$platform/android.jar")" -d "$(native "$work/classes")" \
  "$(native "$here")/com/kubuno/mobile/KubunoActivity.java"
"$tools/d8$bat" --min-api 24 --lib "$(native "$platform/android.jar")" --output "$(native "$work")" \
  "$(native "$work")"/classes/com/kubuno/mobile/*.class

# 2. The APK itself.
stamp="$work/stamp"; : > "$stamp"
cargo apk build "$@"

# 3. Add the dex to every APK that build just wrote, align, sign.
release=0; for a in "$@"; do [ "$a" = "--release" ] && release=1; done
if [ "$release" = 1 ] && [ -n "${CARGO_APK_RELEASE_KEYSTORE:-}" ]; then
  keystore="$CARGO_APK_RELEASE_KEYSTORE"; storepass="${CARGO_APK_RELEASE_KEYSTORE_PASSWORD:-}"
else
  keystore="$HOME/.android/debug.keystore"; storepass="android"   # the key cargo-apk itself signs debug builds with
fi
found=0
while IFS= read -r apk; do
  found=1; apk="$(cd "$(dirname "$apk")" && pwd)/$(basename "$apk")"
  ( cd "$work" && "$tools/aapt$exe" add "$(native "$apk")" classes.dex >/dev/null )
  "$tools/zipalign$exe" -f -p 4 "$(native "$apk")" "$(native "$apk").aligned"
  mv -f "$apk.aligned" "$apk"
  "$tools/apksigner$bat" sign --ks "$(native "$keystore")" --ks-pass "pass:$storepass" "$(native "$apk")"
  echo "build-apk: classes.dex added and signed: $apk"
done < <(find "$target" -path '*/apk/*.apk' ! -name '*-unaligned.apk' -newer "$stamp" 2>/dev/null)
[ "$found" = 1 ] || { echo "build-apk: cargo apk wrote no APK under $target" >&2; exit 1; }

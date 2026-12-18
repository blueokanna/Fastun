#!/usr/bin/env bash
# Run on a disposable Linux CI runner with the Android SDK and KVM.
set -euo pipefail
export PATH="$ANDROID_HOME/cmdline-tools/latest/bin:$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:$PATH"
export ANDROID_AVD_HOME="$RUNNER_TEMP/fastun-avd"
export ANDROID_SERIAL=emulator-5554
mkdir -p "$ANDROID_AVD_HOME"
image='system-images;android-35;google_apis;x86_64'
sdkmanager 'emulator' 'platform-tools' 'platforms;android-35' 'build-tools;36.0.0' "$image"
avdmanager create avd --name fastun35 --package "$image" --device pixel_5 <<< no
sudo chown "$USER" /dev/kvm
emulator -avd fastun35 -port 5554 -no-snapshot -no-window -no-audio -no-boot-anim \
  -gpu swiftshader_indirect -cores 4 -memory 3072 -no-metrics > "$RUNNER_TEMP/emulator.log" 2>&1 &
pid=$!
cleanup() {
  local status=$?
  if (( status != 0 )); then
    tail -n 120 "$RUNNER_TEMP/emulator.log" || true
  fi
  kill "$pid" 2>/dev/null || true
  exit "$status"
}
trap cleanup EXIT
timeout 180 adb wait-for-device
timeout 180 adb shell 'until [ "$(getprop sys.boot_completed)" = 1 ]; do sleep 1; done'
python3 .github/scripts/android-vpn.py
# ARM64 coverage on this image uses the native bridge for app libraries.
if [[ $FASTUN_TARGET == aarch64-linux-android ]]; then
  exit 0
fi
adb root
timeout 60 adb wait-for-device
test "$(adb shell id -u)" = 0

push_test() {
  local binary
  binary=$(jq -ers --arg name "$2" '
    [.[] | select(.reason == "compiler-artifact" and .target.name == $name and .executable != null) | .executable]
    | if length == 1 then .[0] else error("expected one test executable") end
  ' "$RUNNER_TEMP/$1.jsonl")
  adb push "$binary" "/data/local/tmp/$3"
  adb shell chmod 755 "/data/local/tmp/$3"
}
push_test alloc fastun alloc-lib
push_test alloc native native
push_test i686 fastun i686-lib
push_test i686 native i686-native
push_test std fastun std-lib
push_test std native native-std
push_test std device device
push_test std tap tap
adb push "$FASTUN_NOSTD_DIR/target/$FASTUN_TARGET/release/fastun-nostd-test" /data/local/tmp/standalone
adb shell chmod 755 /data/local/tmp/standalone
adb push .github/scripts/android-guest.sh /data/local/tmp/fastun.sh
adb shell unshare -m -n /system/bin/sh /data/local/tmp/fastun.sh

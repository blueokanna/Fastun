"""Build and run the ordinary VPN app on the disposable fastun35 CI emulator."""

import os
from pathlib import Path
import subprocess
import tempfile
import time
import zipfile


sdk = Path(os.environ["ANDROID_HOME"])
tools = sdk / "build-tools/36.0.0"
platform = sdk / "platforms/android-35/android.jar"
java = Path(os.environ["JAVA_HOME"]) / "bin"
app = Path("tests/nostd/android").resolve()
target = os.environ["FASTUN_TARGET"]
abi = {"x86_64-linux-android": "x86_64", "aarch64-linux-android": "arm64-v8a"}[target]
library = app.parent / "target" / target / "release/libfastun_nostd_test.so"
package = "org.fastun.verify"
exe = ".exe" if os.name == "nt" else ""
bat = ".bat" if os.name == "nt" else ""


def adb(*args):
    return subprocess.check_output(
        [sdk / "platform-tools" / ("adb" + exe), "-s", os.environ["ANDROID_SERIAL"], *args],
        text=True, errors="replace", timeout=60,
    ).strip()


def build(directory):
    def run(*args):
        subprocess.run(args, cwd=directory, check=True)

    run(java / ("javac" + exe), "--release", "8", "-classpath", platform,
        "-d", "classes", app / "Main.java")
    run(tools / ("d8" + bat), "--lib", platform, "--min-api", "24", "--output", ".",
        *(directory / "classes").rglob("*.class"))
    run(tools / ("aapt2" + exe), "link", "-I", platform, "-o", "app.apk",
        "--manifest", app / "AndroidManifest.xml")
    with zipfile.ZipFile(directory / "app.apk", "a", compression=zipfile.ZIP_DEFLATED) as apk:
        apk.write(directory / "classes.dex", "classes.dex")
        apk.write(library, f"lib/{abi}/{library.name}")
    run(tools / ("zipalign" + exe), "-f", "4", "app.apk", "aligned.apk")
    # The signing key lives only for this test run.
    run(java / ("keytool" + exe), "-genkeypair", "-keystore", "test.jks", "-alias", "test",
        "-storepass", "local-test", "-keypass", "local-test", "-dname", "CN=FastunTest",
        "-keyalg", "RSA", "-validity", "2")
    run(tools / ("apksigner" + bat), "sign", "--ks", "test.jks", "--ks-pass", "pass:local-test",
        "--out", "test.apk", "aligned.apk")


def verify():
    # Only the local test package has permission to use this VPN. Android assigns its UID.
    adb("shell", "cmd", "appops", "set", package, "ACTIVATE_VPN", "allow")
    adb("shell", "am", "start", "-W", "-n", package + "/.Main")
    pid = adb("shell", "pidof", "-s", package)
    deadline = time.monotonic() + 35
    while time.monotonic() < deadline:
        logs = adb("logcat", "-d", "--pid=" + pid, "-s", "FastunVPN", "AndroidRuntime")
        if "PASS uid=" in logs:
            print(logs)
            return
        if "FAIL" in logs or "FATAL EXCEPTION" in logs:
            break
        time.sleep(0.5)
    raise RuntimeError(f"VPN test failed on {abi}\n{logs}")


if __name__ == "__main__":
    if adb("shell", "getprop", "ro.boot.qemu.avd_name") != "fastun35":
        raise RuntimeError("Expected the fastun35 test emulator")
    if adb("shell", "getenforce") != "Enforcing" or adb("shell", "id", "-u") != "2000":
        raise RuntimeError("Run the VPN test before adb root with SELinux enforcing")
    with tempfile.TemporaryDirectory() as tmp:
        build(Path(tmp))
        adb("install", "--no-incremental", Path(tmp) / "test.apk")
        try:
            verify()
        finally:
            adb("uninstall", package)

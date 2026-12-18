package org.fastun.verify;

import android.app.Activity;
import android.content.Intent;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.NetworkRequest;
import android.net.VpnService;
import android.os.Bundle;
import android.os.ParcelFileDescriptor;
import android.os.Process;
import android.util.Log;
import java.net.DatagramPacket;
import java.net.DatagramSocket;
import java.net.InetAddress;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;

/** A single local VPN session in a disposable emulator. Only this package uses the VPN. */
public final class Main extends Activity {
    private static final String TAG = "FastunVPN";
    private static final int VPN_CONSENT = 1;
    private static native int echo(int fd);
    static { System.loadLibrary("fastun_nostd_test"); }

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        if (state != null) return;
        Intent consent = VpnService.prepare(this);
        if (consent == null) {
            startVpn();
        } else {
            startActivityForResult(consent, VPN_CONSENT);
        }
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (request == VPN_CONSENT) {
            if (result == RESULT_OK) {
                startVpn();
            } else {
                Log.e(TAG, "FAIL VPN consent was denied");
            }
        }
    }

    private void startVpn() {
        startService(new Intent(this, Loop.class));
    }

    public static final class Loop extends VpnService {
        @Override public int onStartCommand(Intent request, int flags, int id) {
            new Thread(() -> {
                try {
                    if (Process.myUid() < Process.FIRST_APPLICATION_UID) {
                        throw new AssertionError("Expected an application UID");
                    }
                    test();
                    Log.i(TAG, "PASS uid=" + Process.myUid());
                } catch (Throwable failure) {
                    Log.e(TAG, "FAIL", failure);
                } finally {
                    stopSelf(id);
                }
            }).start();
            return START_NOT_STICKY;
        }

        private void test() throws Exception {
            ConnectivityManager manager = getSystemService(ConnectivityManager.class);
            CountDownLatch ready = new CountDownLatch(1);
            CountDownLatch closed = new CountDownLatch(1);
            ConnectivityManager.NetworkCallback callback = new ConnectivityManager.NetworkCallback() {
                @Override public void onAvailable(Network network) { ready.countDown(); }
                @Override public void onLost(Network network) { closed.countDown(); }
            };
            manager.registerNetworkCallback(new NetworkRequest.Builder()
                .removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
                .addTransportType(NetworkCapabilities.TRANSPORT_VPN).build(), callback);
            try (ParcelFileDescriptor vpn = new Builder().setSession("Fastun local test")
                    .addAllowedApplication(getPackageName()).setMtu(1400)
                    .addAddress("10.189.0.1", 24).addAddress("fd89::1", 64)
                    .addRoute("10.189.0.2", 32).addRoute("fd89::2", 128).establish()) {
                if (vpn == null || !ready.await(8, TimeUnit.SECONDS)) {
                    throw new AssertionError("VPN did not become available");
                }
                FutureTask<Integer> nativeTest = new FutureTask<>(() -> echo(vpn.detachFd()));
                new Thread(nativeTest).start();
                checkEcho("10.189.0.2");
                checkEcho("fd89::2");
                int result = nativeTest.get(8, TimeUnit.SECONDS);
                if (result != 0) throw new AssertionError("Native I/O failed with " + result);
                if (!closed.await(8, TimeUnit.SECONDS)) {
                    throw new AssertionError("VPN remained active after Rust dropped its handles");
                }
            } finally {
                manager.unregisterNetworkCallback(callback);
            }
        }

        private void checkEcho(String peer) throws Exception {
            byte[] token = "fastun-vpn".getBytes(StandardCharsets.US_ASCII);
            try (DatagramSocket socket = new DatagramSocket()) {
                socket.connect(InetAddress.getByName(peer), 32132);
                socket.setSoTimeout(5000);
                socket.send(new DatagramPacket(token, token.length));
                DatagramPacket reply = new DatagramPacket(new byte[128], 128);
                socket.receive(reply);
                if (!Arrays.equals(Arrays.copyOf(reply.getData(), reply.getLength()), token)) {
                    throw new AssertionError("Unexpected reply from " + peer);
                }
                Log.i(TAG, "Verified UDP echo from " + peer);
            }
        }
    }
}

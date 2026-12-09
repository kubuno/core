package com.kubuno.mobile;

import android.app.NativeActivity;
import android.content.Intent;

/**
 * The only Java in the Kubuno Android shell. A pure-Rust NativeActivity cannot receive Activity.onActivityResult
 * (file picker, camera), onRequestPermissionsResult (location) nor onNewIntent (notification tapped while the app runs), so this subclass keeps them and
 * the Rust shell reads them through JNI when the activity resumes (the system always delivers both before onResume).
 * Modules never touch it: they only declare it as their activity in the manifest.
 */
public class KubunoActivity extends NativeActivity {
    private int pendingRequest = -1;
    private int pendingResult;
    private Intent pendingData;
    private int permissionRequest = -1;
    private boolean permissionGranted;

    @Override
    protected synchronized void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        pendingRequest = requestCode;
        pendingResult = resultCode;
        pendingData = data;
    }

    @Override
    public synchronized void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        permissionRequest = requestCode;
        // Granted when any requested permission was (fine or coarse location).
        permissionGranted = false;
        for (int r : grantResults) if (r == 0) permissionGranted = true;
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        // getIntent() now returns the new intent: the Rust side reads the notification extras from it.
        setIntent(intent);
    }

    /** The request code of the result waiting to be read, or -1 when there is none. */
    public synchronized int resultRequest() { return pendingRequest; }

    public synchronized int resultCode() { return pendingResult; }

    public synchronized Intent resultData() { return pendingData; }

    /** The request code of the permission answer waiting to be read, or -1. */
    public synchronized int permissionRequest() { return permissionRequest; }

    public synchronized boolean permissionGranted() { return permissionGranted; }

    public synchronized void clearPermission() { permissionRequest = -1; }

    /** Forget the pending result once Rust has read it. */
    public synchronized void clearResult() {
        pendingRequest = -1;
        pendingData = null;
    }
}

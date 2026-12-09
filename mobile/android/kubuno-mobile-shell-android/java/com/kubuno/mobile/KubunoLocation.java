package com.kubuno.mobile;

import android.location.Location;
import android.location.LocationListener;
import android.os.Bundle;

/**
 * Forwards LocationManager callbacks to Rust. LocationListener is an interface, which JNI cannot implement from
 * Rust alone; the two static natives are registered by the shell (RegisterNatives) when it first starts a location
 * request. An absent value (altitude, bearing, speed, accuracy) is sent as NaN.
 */
public final class KubunoLocation implements LocationListener {
    private final long id;

    public KubunoLocation(long id) { this.id = id; }

    static native void nativeFix(long id, double lat, double lon, double accuracy, double altitude, double bearing, double speed, long timeMs);

    static native void nativeProvider(long id, boolean enabled);

    @Override
    public void onLocationChanged(Location l) {
        nativeFix(id, l.getLatitude(), l.getLongitude(),
            l.hasAccuracy() ? l.getAccuracy() : Double.NaN,
            l.hasAltitude() ? l.getAltitude() : Double.NaN,
            l.hasBearing() ? l.getBearing() : Double.NaN,
            l.hasSpeed() ? l.getSpeed() : Double.NaN,
            l.getTime());
    }

    @Override
    public void onProviderEnabled(String provider) { nativeProvider(id, true); }

    @Override
    public void onProviderDisabled(String provider) { nativeProvider(id, false); }

    // Required before API 30, never called after.
    @Override
    public void onStatusChanged(String provider, int status, Bundle extras) { }
}

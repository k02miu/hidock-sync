-keepclassmembers class dev.hidock.sync.usb.HidockUsbPlugin {
    @app.tauri.annotation.Command <methods>;
    @app.tauri.annotation.ActivityCallback <methods>;
}
-keep class dev.hidock.sync.usb.HidockUsbPlugin { public <init>(android.app.Activity); }
-keep class dev.hidock.sync.usb.NativeBridge { native <methods>; }

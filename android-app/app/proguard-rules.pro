# Rust is loaded by name and JNI symbols contain the Kotlin class and method names.
-keep class org.omni.android.core.NativeBridge { native <methods>; }

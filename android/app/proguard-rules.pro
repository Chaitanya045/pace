# JNA (required by UniFFI Kotlin bindings)
-keep class com.sun.jna.** { *; }
-keepclassmembers class * extends com.sun.jna.** { *; }
-dontwarn com.sun.jna.**

# UniFFI generated Kotlin bindings for pace-client-core
-keep class uniffi.pace_client_core.** { *; }
-keepclassmembers class uniffi.pace_client_core.** { *; }

# kotlinx.serialization serializer metadata
-keepattributes *Annotation*, InnerClasses
-dontnote kotlinx.serialization.AnnotationsKt
-keepclassmembers class kotlinx.serialization.json.** {
    *** Companion;
}
-keepclasseswithmembers class kotlinx.serialization.json.** {
    kotlinx.serialization.KSerializer serializer(...);
}
-keep,includedescriptorclasses class com.pace.voice.**$$serializer { *; }
-keepclassmembers class com.pace.voice.** {
    *** Companion;
}
-keepclasseswithmembers class com.pace.voice.** {
    kotlinx.serialization.KSerializer serializer(...);
}

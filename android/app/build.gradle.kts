plugins { id("com.android.application") }
android {
    namespace = "io.splashpad.walkie"
    compileSdk = 36
    defaultConfig {
        applicationId = "io.splashpad.walkie"
        minSdk = 26
        targetSdk = 35
        versionCode = 5
        versionName = "1.0.1"
        ndk { abiFilters += providers.environmentVariable("WALKIE_ANDROID_ABI").orElse("arm64-v8a").get() }
    }
    sourceSets["main"].jniLibs.srcDir("../jniLibs")
    buildTypes { getByName("debug") { isDebuggable = true } }
}

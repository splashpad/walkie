plugins { id("com.android.application") }
android {
    namespace = "io.splashpad.walkie"
    compileSdk = 36
    defaultConfig {
        applicationId = "io.splashpad.walkie"
        minSdk = 26
        targetSdk = 35
        versionCode = 11
        versionName = "1.3.0"
        resValue("string", "app_name", "Walkie")
        ndk { abiFilters += providers.environmentVariable("WALKIE_ANDROID_ABI").orElse("arm64-v8a").get() }
    }
    sourceSets["main"].jniLibs.srcDir("../jniLibs")
    buildTypes { getByName("debug") { isDebuggable = true } }
}

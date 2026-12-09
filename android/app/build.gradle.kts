plugins { id("com.android.application") }
val p2pPoc = providers.environmentVariable("WALKIE_P2P_POC").orElse("0").get() == "1"
android {
    namespace = "io.splashpad.walkie"
    compileSdk = 36
    defaultConfig {
        applicationId = if (p2pPoc) "io.splashpad.walkie.p2p" else "io.splashpad.walkie"
        minSdk = 26
        targetSdk = 35
        versionCode = 6
        versionName = if (p2pPoc) "1.0.1-p2p.1" else "1.0.1"
        resValue("string", "app_name", if (p2pPoc) "Walkie P2P Test" else "Walkie")
        ndk { abiFilters += providers.environmentVariable("WALKIE_ANDROID_ABI").orElse("arm64-v8a").get() }
    }
    sourceSets["main"].jniLibs.srcDir("../jniLibs")
    buildTypes { getByName("debug") { isDebuggable = true } }
}

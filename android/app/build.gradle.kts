plugins { id("com.android.application") }
val p2pPoc = providers.environmentVariable("WALKIE_P2P_POC").orElse("0").get() == "1"
val transport = providers.environmentVariable("WALKIE_VOICE_TRANSPORT").orElse("p2p").get()
require(transport in listOf("p2p", "relay")) { "Invalid voice transport" }
require(!p2pPoc || transport == "p2p") { "P2P test package requires P2P transport" }
android {
    namespace = "io.splashpad.walkie"
    compileSdk = 36
    defaultConfig {
        applicationId = if (p2pPoc) "io.splashpad.walkie.p2p" else if (transport == "relay") "io.splashpad.walkie.legacy" else "io.splashpad.walkie"
        minSdk = 26
        targetSdk = 35
        versionCode = 7
        versionName = if (p2pPoc) "1.1.0-p2p.2" else "1.1.0"
        resValue("string", "app_name", if (p2pPoc) "Walkie P2P Test" else if (transport == "relay") "Walkie Legacy" else "Walkie")
        ndk { abiFilters += providers.environmentVariable("WALKIE_ANDROID_ABI").orElse("arm64-v8a").get() }
    }
    sourceSets["main"].jniLibs.srcDir("../jniLibs")
    buildTypes { getByName("debug") { isDebuggable = true } }
}

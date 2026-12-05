package sh.hyperme.visor.mobile;

import android.webkit.WebSettings;
import android.webkit.WebView;
import com.getcapacitor.BridgeActivity;
import com.getcapacitor.Plugin;
import com.getcapacitor.annotation.CapacitorPlugin;

public class MainActivity extends BridgeActivity {
    @Override public void onCreate(android.os.Bundle state) {
        registerPlugin(VisorPlugin.class);
        super.onCreate(state);
    }

    @Override protected void load() {
        // The UI is served from the bundled HTTPS origin. The WebView has no
        // reason to load Android content providers or arbitrary local files.
        WebView webView = findViewById(com.getcapacitor.android.R.id.webview);
        WebSettings settings = webView.getSettings();
        settings.setAllowContentAccess(false);
        settings.setAllowFileAccess(false);

        // Capacitor 8 loads its built-ins before these replacements, then loads
        // the first page. Remove the unused interfaces before any app script runs.
        bridgeBuilder.addPluginInstance(new DisabledCapacitorCookies());
        bridgeBuilder.addPluginInstance(new DisabledCapacitorHttp());
        super.load();
    }

    @CapacitorPlugin(name = "CapacitorCookies")
    private static final class DisabledCapacitorCookies extends Plugin {
        @Override public void load() {
            getBridge().getWebView().removeJavascriptInterface("CapacitorCookiesAndroidInterface");
        }
    }

    @CapacitorPlugin(name = "CapacitorHttp")
    private static final class DisabledCapacitorHttp extends Plugin {
        @Override public void load() {
            getBridge().getWebView().removeJavascriptInterface("CapacitorHttpAndroidInterface");
        }
    }
}

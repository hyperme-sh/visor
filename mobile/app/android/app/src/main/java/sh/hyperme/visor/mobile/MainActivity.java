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
        bridgeBuilder.addPluginInstance(new DisabledCapacitorCookies(webView));
        bridgeBuilder.addPluginInstance(new DisabledCapacitorHttp(webView));
        super.load();
    }

    private abstract static class DisabledWebPlugin extends Plugin {
        private final WebView webView;
        private final String interfaceName;

        DisabledWebPlugin(WebView webView, String interfaceName) {
            this.webView = webView;
            this.interfaceName = interfaceName;
        }

        @Override public final void load() {
            webView.removeJavascriptInterface(interfaceName);
        }
    }

    @CapacitorPlugin(name = "CapacitorCookies")
    private static final class DisabledCapacitorCookies extends DisabledWebPlugin {
        DisabledCapacitorCookies(WebView webView) {
            super(webView, "CapacitorCookiesAndroidInterface");
        }
    }

    @CapacitorPlugin(name = "CapacitorHttp")
    private static final class DisabledCapacitorHttp extends DisabledWebPlugin {
        DisabledCapacitorHttp(WebView webView) {
            super(webView, "CapacitorHttpAndroidInterface");
        }
    }
}

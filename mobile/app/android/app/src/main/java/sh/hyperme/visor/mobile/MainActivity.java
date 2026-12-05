package sh.hyperme.visor.mobile;

import android.webkit.WebSettings;
import android.webkit.WebView;
import com.getcapacitor.BridgeActivity;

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
        super.load();
    }
}

package test.local.browser;
import android.app.Activity;
public final class Browser extends Activity {
    public void onCreate(android.os.Bundle state) {
        super.onCreate(state);
        String url = "http://127.0.0.1:17891/login/flow/1";
        if (!url.equals(getIntent().getDataString())) { finish(); return; }
        new Thread(() -> {
            try {
                java.net.HttpURLConnection c = (java.net.HttpURLConnection)new java.net.URL(url).openConnection();
                c.setInstanceFollowRedirects(false);
                c.getResponseCode();
                c.disconnect();
            } catch (Exception e) { }
            runOnUiThread(this::finish);
        }).start();
    }
}

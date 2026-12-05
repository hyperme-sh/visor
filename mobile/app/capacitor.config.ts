import { env } from 'node:process';
import { nativeConfig } from './native-config';
import type { CapacitorConfig } from '@capacitor/cli';
const config: CapacitorConfig = {
  appId: 'sh.hyperme.visor.mobile',
  appName: 'Visor',
  webDir: 'dist',
  // Capacitor's Android debug logs can include WebView message payloads.
  android: { loggingBehavior: 'none' },
  plugins: {
    Visor: nativeConfig(env),
    CapacitorCookies: { enabled: false },
    CapacitorHttp: { enabled: false },
  },
  // Bundle-local UI only: no remote server, cleartext origin or navigation allowlist.
  server: { androidScheme: 'https', hostname: 'localhost' },
};
export default config;

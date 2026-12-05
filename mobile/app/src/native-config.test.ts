import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import config from '../capacitor.config';
import { nativeConfig } from '../native-config';
const valid = {
  VISOR_MOBILE_ISSUER: 'https://identity.example/realms/public',
  VISOR_MOBILE_AUTH_ORIGIN: 'https://auth.example',
  VISOR_MOBILE_PLANE_ORIGIN: 'https://plane.example',
  VISOR_MOBILE_WORKSPACE_ID: 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee',
  VISOR_MOBILE_WORKSPACE_NAME: 'Workspace',
};
describe('native-only service configuration', () => {
  it('allows an unconfigured build without inventing live origins', () => expect(nativeConfig({})).toEqual({}));
  it('accepts only complete HTTPS configuration with a canonical target', () => {
    expect(nativeConfig(valid).workspaceId).toBe(valid.VISOR_MOBILE_WORKSPACE_ID);
    expect(() => nativeConfig({VISOR_MOBILE_ISSUER: valid.VISOR_MOBILE_ISSUER})).toThrow();
    for (const url of ['http://plane.example', 'https://user:secret@plane.example', 'https://plane.example/path', 'https://plane.example?token=secret']) {
      expect(() => nativeConfig({...valid, VISOR_MOBILE_PLANE_ORIGIN:url})).toThrow();
    }
  });
});

it('keeps Conductor optional and refuses unsafe or incomplete origins', () => {
  expect(nativeConfig(valid).conductorOrigin).toBeUndefined();
  expect(nativeConfig({...valid,VISOR_MOBILE_CONDUCTOR_ORIGIN:'https://conductor.example'}).conductorOrigin).toBe('https://conductor.example');
  expect(() => nativeConfig({VISOR_MOBILE_CONDUCTOR_ORIGIN:'https://conductor.example'})).toThrow();
  for (const origin of ['http://conductor.example','https://user:secret@conductor.example','https://conductor.example/path','https://conductor.example?token=secret']) {
    expect(() => nativeConfig({...valid,VISOR_MOBILE_CONDUCTOR_ORIGIN:origin})).toThrow();
  }
});

it('accepts public Conductor CA configuration and refuses private keys', () => {
  const ca = '-----BEGIN CERTIFICATE-----\nYWJj\n-----END CERTIFICATE-----\n';
  expect(nativeConfig({...valid,VISOR_MOBILE_CONDUCTOR_CA_PEM:ca}).conductorCaPem).toBe(ca);
  expect(() => nativeConfig({VISOR_MOBILE_CONDUCTOR_CA_PEM:ca})).toThrow();
  for (const bad of ['private-key', ca.replaceAll('CERTIFICATE','PRIVATE KEY'), ca+ca]) {
    expect(() => nativeConfig({...valid,VISOR_MOBILE_CONDUCTOR_CA_PEM:bad})).toThrow();
  }
});

it('keeps phone feedback disabled without an explicit complete native destination', () => {
  expect(nativeConfig(valid).feedbackEnabled).toBeUndefined();
  const enabled = {...valid,VISOR_MOBILE_FEEDBACK_ENABLED:'true',VISOR_MOBILE_FEEDBACK_INTAKE_ORIGIN:'https://intake.example'};
  expect(nativeConfig(enabled).feedbackEnabled).toBe(true);
  expect(() => nativeConfig({...valid,VISOR_MOBILE_FEEDBACK_ENABLED:'true'})).toThrow();
  expect(() => nativeConfig({...valid,VISOR_MOBILE_FEEDBACK_INTAKE_ORIGIN:'https://intake.example'})).toThrow();
  for (const origin of ['http://intake.example','https://u:p@intake.example','https://intake.example/path','https://intake.example?secret=x']) expect(() => nativeConfig({...enabled,VISOR_MOBILE_FEEDBACK_INTAKE_ORIGIN:origin})).toThrow();
});

it('restricts WebView content before the bridge loads the bundled app', () => {
  const activity = readFileSync(new URL(
    '../android/app/src/main/java/sh/hyperme/visor/mobile/MainActivity.java', import.meta.url,
  ), 'utf8');
  const bridgeSetup = activity.match(/protected void load\(\)\s*\{([\s\S]*?)\n    \}/)?.[1] ?? '';
  expect(bridgeSetup).toContain('super.load();');
  const beforeBridge = bridgeSetup.split('super.load();', 1)[0];
  expect(beforeBridge).toMatch(/settings\.setAllowContentAccess\(false\);/);
  expect(beforeBridge).toMatch(/settings\.setAllowFileAccess\(false\);/);

  const page = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  const policy = page.match(/http-equiv="Content-Security-Policy" content="([^"]+)"/)?.[1];
  expect(policy?.split(';').map(directive => directive.trim())).toContain("frame-src 'none'");
});

it('removes the unused Android plugin interfaces before Capacitor loads the first page', () => {
  const activity = readFileSync(new URL(
    '../android/app/src/main/java/sh/hyperme/visor/mobile/MainActivity.java', import.meta.url,
  ), 'utf8');
  const [, beforeBridge] = activity.split('settings.setAllowContentAccess(false);', 2);
  const pluginSetup = beforeBridge?.split('super.load();', 1)[0];
  expect(activity).toContain('webView.removeJavascriptInterface(interfaceName);');
  for (const plugin of ['CapacitorCookies', 'CapacitorHttp']) {
    expect(pluginSetup).toContain(`bridgeBuilder.addPluginInstance(new Disabled${plugin}(webView));`);
    expect(activity).toContain(`@CapacitorPlugin(name = "${plugin}")`);
    expect(activity).toContain(`super(webView, "${plugin}AndroidInterface");`);
    expect(config.plugins?.[plugin]?.enabled).toBe(false);
  }

  // Guard the initialization order this relies on when updating Capacitor.
  const capacitor = readFileSync(new URL(
    '../node_modules/@capacitor/android/capacitor/src/main/java/com/getcapacitor/Bridge.java', import.meta.url,
  ), 'utf8');
  expect(capacitor).toMatch(/this\.registerAllPlugins\(\);\s*this\.loadWebView\(\);/);
  const registerPlugins = capacitor.match(/private void registerAllPlugins\(\)\s*\{([\s\S]*?)\n    \}/)?.[1] ?? '';
  const [builtIns] = registerPlugins.split('for (Plugin plugin : pluginInstances)', 1);
  expect(builtIns).toContain('registerPlugin(com.getcapacitor.plugin.CapacitorCookies.class);');
  expect(builtIns).toContain('registerPlugin(com.getcapacitor.plugin.CapacitorHttp.class);');
  expect(registerPlugins).toMatch(/for \(Plugin plugin : pluginInstances\)\s*\{\s*registerPluginInstance\(plugin\);/);
});

it('keeps Android WebView bridge payloads out of Capacitor logs', () => {
  expect(config.android?.loggingBehavior).toBe('none');
});

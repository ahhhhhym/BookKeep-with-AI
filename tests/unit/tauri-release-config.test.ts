import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import packageInfo from '../../package.json';
import packageLock from '../../package-lock.json';
import tauriConfig from '../../src-tauri/tauri.conf.json';
import { APP_VERSION } from '../../src/shared/app-version';

describe('Tauri release configuration', () => {
  it('uses version 1.0.0 in the app and both package managers', () => {
    const manifest = readFileSync(new URL('../../src-tauri/Cargo.toml', import.meta.url), 'utf8');
    const cargoLock = readFileSync(new URL('../../src-tauri/Cargo.lock', import.meta.url), 'utf8');
    const cargoPackage = manifest.split(/^\[/m)[1];
    const lockedPackage = cargoLock.split(/^\[\[package\]\]/m)
      .find((entry) => /^name = "bookkeepai"$/m.test(entry));

    expect(packageInfo.version).toBe('1.0.0');
    expect(packageLock.version).toBe('1.0.0');
    expect(packageLock.packages[''].version).toBe('1.0.0');
    expect(APP_VERSION).toBe('1.0.0');
    expect(cargoPackage).toMatch(/^version = "1\.0\.0"$/m);
    expect(lockedPackage).toMatch(/^version = "1\.0\.0"$/m);
    expect(tauriConfig.version).toBe('1.0.0');
  });

  it('uses the Vite development server and the Tauri renderer build', () => {
    expect(tauriConfig.build).toMatchObject({
      beforeDevCommand: 'npm run dev:renderer',
      beforeBuildCommand: 'npm run build:renderer:tauri',
      devUrl: 'http://127.0.0.1:5273',
      frontendDist: '../dist/renderer',
    });
    expect(packageInfo).not.toHaveProperty('main');
    expect(packageInfo).not.toHaveProperty('allowScripts');
    expect(packageInfo.devDependencies).toHaveProperty(['@tauri-apps/cli']);
    expect(packageInfo.scripts).toMatchObject({
      dev: 'npx --no-install tauri dev',
      build: 'npm run build:renderer:tauri',
      'dev:renderer': 'vite --config vite.config.ts',
      'build:renderer:tauri': 'node scripts/build-tauri-renderer.mjs',
      'tauri:build': 'npx --no-install tauri build',
    });
  });

  it('configures current-user NSIS installs with Simplified Chinese as the fallback language', () => {
    expect(tauriConfig.bundle).toMatchObject({
      active: true,
      targets: ['nsis'],
      icon: ['icons/icon.png', 'icons/icon.ico'],
      windows: {
        nsis: {
          languages: ['SimpChinese', 'English'],
          displayLanguageSelector: false,
          installMode: 'currentUser',
        },
      },
    });
  });

  it('allows local image previews under the Tauri production CSP', () => {
    const directives = tauriConfig.app.security.csp.split(';').map((directive) => directive.trim());
    const imageSources = directives.find((directive) => directive.startsWith('img-src '))?.split(/\s+/);

    expect(imageSources).toContain('http://bookkeep.localhost');
    expect(directives).toEqual(expect.arrayContaining([
      "default-src 'none'",
      "script-src 'self'",
      "object-src 'none'",
      "frame-ancestors 'none'",
    ]));
  });
});

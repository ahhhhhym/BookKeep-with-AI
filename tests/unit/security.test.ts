import { describe, expect, it, vi } from 'vitest';
import { APP_ORIGIN } from '../../src/shared/constants';
import { DEV_SERVER_ORIGIN, REQUIRED_PRODUCTION_DIRECTIVES, buildContentSecurityPolicy } from '../../src/shared/csp';
import {
  allowedRendererOrigins,
  attachNavigationGuards,
  buildSecureWebPreferences,
  frameOrigin,
  isAllowedNavigation,
  resolveDevServerUrl,
} from '../../src/main/security/window-options';

describe('窗口安全选项', () => {
  it('渲染进程禁用 Node 集成并开启隔离与沙箱', () => {
    const preferences = buildSecureWebPreferences({ preloadPath: 'C:\\app\\preload\\index.cjs', devTools: false });
    expect(preferences.contextIsolation).toBe(true);
    expect(preferences.sandbox).toBe(true);
    expect(preferences.nodeIntegration).toBe(false);
    expect(preferences.nodeIntegrationInWorker).toBe(false);
    expect(preferences.nodeIntegrationInSubFrames).toBe(false);
    expect(preferences.webviewTag).toBe(false);
    expect(preferences.webSecurity).toBe(true);
    expect(preferences.devTools).toBe(false);
    expect(preferences.preload).toBe('C:\\app\\preload\\index.cjs');
  });

  it('生产环境默认不开放开发者工具', () => {
    expect(buildSecureWebPreferences({ preloadPath: 'x', devTools: false }).devTools).toBe(false);
    expect(buildSecureWebPreferences({ preloadPath: 'x', devTools: true }).devTools).toBe(true);
  });
});

describe('内容安全策略', () => {
  it('生产策略覆盖必需指令且禁止外部连接', () => {
    const policy = buildContentSecurityPolicy('production');
    for (const directive of REQUIRED_PRODUCTION_DIRECTIVES) {
      expect(policy).toContain(directive);
    }
    expect(policy).not.toContain('unsafe-eval');
    expect(policy).not.toContain('http:');
    expect(policy).not.toContain('https:');
  });

  it('开发策略只对本地 dev server 放宽', () => {
    const policy = buildContentSecurityPolicy('development');
    expect(policy).toContain('http://127.0.0.1:5273');
    expect(policy).toContain("style-src 'self' 'unsafe-inline'");
    expect(policy).not.toContain('https://');
  });
});

describe('来源与导航白名单', () => {
  it('打包版忽略开发服务器环境变量，开发版只接受指定来源', () => {
    expect(resolveDevServerUrl(DEV_SERVER_ORIGIN, true)).toBeNull();
    expect(resolveDevServerUrl(DEV_SERVER_ORIGIN, false)).toBe(DEV_SERVER_ORIGIN);
    expect(resolveDevServerUrl(` ${DEV_SERVER_ORIGIN} `, false)).toBe(DEV_SERVER_ORIGIN);
    for (const value of [undefined, '', DEV_SERVER_ORIGIN + '/', 'http://localhost:5273', 'https://example.com']) {
      expect(resolveDevServerUrl(value, false)).toBeNull();
    }
  });

  it('拦截白名单外的导航和重定向，并拒绝新窗口及 webview', () => {
    type Listener = (event: { preventDefault(): void; url?: string }, url: string) => void;
    const on = vi.fn<(name: string, listener: Listener) => void>();
    const setWindowOpenHandler = vi.fn<(handler: () => { action: 'deny' }) => void>();
    attachNavigationGuards({ on, setWindowOpenHandler }, allowedRendererOrigins(null));
    expect(setWindowOpenHandler.mock.calls[0][0]()).toEqual({ action: 'deny' });
    const handlers = new Map(on.mock.calls.map(([name, listener]) => [name, listener]));
    for (const name of ['will-navigate', 'will-redirect']) {
      const preventDefault = vi.fn();
      const handler = handlers.get(name)!;
      handler({ preventDefault }, `${APP_ORIGIN}/index.html`);
      handler({ preventDefault, url: `${APP_ORIGIN}/index.html` }, '');
      expect(preventDefault).not.toHaveBeenCalled();
      handler({ preventDefault }, 'https://example.com/');
      handler({ preventDefault, url: 'https://example.com/' }, '');
      expect(preventDefault).toHaveBeenCalledTimes(2);
    }
    const preventDefault = vi.fn();
    handlers.get('will-attach-webview')!({ preventDefault }, `${APP_ORIGIN}/index.html`);
    expect(preventDefault).toHaveBeenCalledOnce();
  });

  it('自定义协议来源按 scheme+host 归一化', () => {
    expect(frameOrigin(`${APP_ORIGIN}/index.html`)).toBe(APP_ORIGIN);
    expect(frameOrigin('http://127.0.0.1:5273/')).toBe('http://127.0.0.1:5273');
    expect(frameOrigin('file:///C:/app/index.html')).toBeNull();
    expect(frameOrigin('about:blank')).toBeNull();
    expect(frameOrigin('data:text/html,x')).toBeNull();
    expect(frameOrigin('https://evil.example/')).toBe('https://evil.example');
  });

  it('只允许打包协议或 dev server 的导航', () => {
    const origins = allowedRendererOrigins(null);
    expect(origins).toEqual([APP_ORIGIN]);
    expect(isAllowedNavigation(`${APP_ORIGIN}/index.html`, origins)).toBe(true);
    expect(isAllowedNavigation('https://example.com/', origins)).toBe(false);
    expect(isAllowedNavigation('file:///C:/Windows/System32/calc.exe', origins)).toBe(false);

    const devOrigins = allowedRendererOrigins('http://127.0.0.1:5273');
    expect(devOrigins).toEqual(['http://127.0.0.1:5273']);
    expect(isAllowedNavigation('http://127.0.0.1:5273/index.html', devOrigins)).toBe(true);
    expect(isAllowedNavigation(`${APP_ORIGIN}/index.html`, devOrigins)).toBe(false);
  });
});

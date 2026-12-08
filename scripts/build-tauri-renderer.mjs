import { readFileSync } from 'node:fs';
import path from 'node:path';
import { build as viteBuild } from 'vite';
import { DIST_RENDERER, ROOT, log } from './lib/paths.mjs';
import { verifyIcons } from './verify-icons.mjs';

const icons = await verifyIcons({ write: false });
if (!icons.ok) throw new Error('图标核验失败');

process.env.BOOKKEEP_RUNTIME = 'tauri';
await viteBuild({
  configFile: path.join(ROOT, 'vite.config.ts'),
  mode: 'production',
  logLevel: 'warn',
});

const html = readFileSync(path.join(DIST_RENDERER, 'index.html'), 'utf8');
if (html.includes('<!--CSP-->') || /<meta\b[^>]*\bhttp-equiv\s*=\s*["']?content-security-policy\b/i.test(html)) {
  throw new Error('Tauri 渲染产物包含 CSP 占位符或静态 CSP meta 标签');
}

log('Tauri renderer built: dist/renderer/index.html (no static CSP meta)');

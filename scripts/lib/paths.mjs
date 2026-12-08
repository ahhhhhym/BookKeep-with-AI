/** 构建脚本共用路径与日志。 */

import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
export const DIST = path.join(ROOT, 'dist');
export const DIST_RENDERER = path.join(DIST, 'renderer');
export const RELEASE = path.join(ROOT, 'release');
export const RESOURCES_LICENSES = path.join(ROOT, 'resources', 'licenses');

export function log(message) {
  console.log(`[bookkeep] ${message}`);
}

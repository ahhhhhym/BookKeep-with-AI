/** 供构建脚本直接导入仓库内的 TypeScript 规格常量。 */

import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { ROOT } from './paths.mjs';

export function loadSharedModule(relativePath) {
  return import(pathToFileURL(path.join(ROOT, relativePath)).href);
}

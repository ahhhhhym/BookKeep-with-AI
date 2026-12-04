import { describe, expect, it } from 'vitest';
import path from 'node:path';
import { isInsideDirectory, isUncOrDevicePath, resolveStorageLayout } from '../../src/main/paths';

describe('Windows UNC 和设备路径', () => {
  it.each([
    '\\\\server\\share\\a.png',
    '//server/share/a.png',
    '\\\\?\\C:\\a.png',
    '\\\\.\\PhysicalDrive0',
    '//?/C:/a.png',
    '//./PhysicalDrive0',
    '\\/server/share/a.png',
  ])('识别并拒绝 %s 作为本地存储目录', (target) => {
    expect(isUncOrDevicePath(target)).toBe(true);
    expect(resolveStorageLayout({ LOCALAPPDATA: target })).toEqual({
      ok: false,
      code: 'STORAGE_UNAVAILABLE',
      reason: 'LOCALAPPDATA_UNC_OR_DEVICE',
    });
  });

  it.each(['C:\\data\\a.png', 'C:/data/a.png', '/data/a.png', 'relative/a.png'])(
    '不会将 %s 识别为 UNC 或设备路径',
    (target) => expect(isUncOrDevicePath(target)).toBe(false),
  );
});

describe('本地存储布局', () => {
  it('LOCALAPPDATA 缺失时返回 STORAGE_UNAVAILABLE（不回退程序目录）', () => {
    const result = resolveStorageLayout({});
    expect(result.ok).toBe(false);
    if (!result.ok) expect(result.code).toBe('STORAGE_UNAVAILABLE');
  });

  it('拒绝相对路径', () => {
    const result = resolveStorageLayout({ LOCALAPPDATA: 'relative\\AppData' });
    expect(result.ok).toBe(false);
  });

  it('根目录固定为 %LOCALAPPDATA%\\BookKeepAI', () => {
    const base = 'C:\\Users\\tester\\AppData\\Local';
    const result = resolveStorageLayout({ LOCALAPPDATA: base });
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.layout.root).toBe(path.join(base, 'BookKeepAI'));
    expect(result.layout.data).toBe(path.join(base, 'BookKeepAI', 'data'));
    expect(result.layout.secrets).toBe(path.join(base, 'BookKeepAI', 'secrets'));
    expect(result.layout.shell).toBe(path.join(base, 'BookKeepAI', 'shell'));
    // 程序目录/工作目录不得出现在任何运行期路径中。
    for (const value of Object.values(result.layout)) {
      expect(value.startsWith(path.join(base, 'BookKeepAI'))).toBe(true);
    }
  });

  it('目录包含判断拒绝前缀伪装', () => {
    expect(isInsideDirectory('C:\\data\\BookKeepAI\\a.db', 'C:\\data\\BookKeepAI')).toBe(true);
    expect(isInsideDirectory('C:\\data\\BookKeepAI', 'C:\\data\\BookKeepAI')).toBe(true);
    expect(isInsideDirectory('C:\\data\\BookKeepAI-evil\\a.db', 'C:\\data\\BookKeepAI')).toBe(false);
    expect(isInsideDirectory('C:\\other\\a.db', 'C:\\data\\BookKeepAI')).toBe(false);
  });

  it.skipIf(process.platform !== 'win32')('Windows 目录包含判断忽略大小写并拒绝越界', () => {
    const directory = 'C:\\data\\BookKeepAI';
    expect(isInsideDirectory('c:\\data\\bookkeepai\\a.db', directory)).toBe(true);
    expect(isInsideDirectory('c:\\data\\bookkeepai-evil\\a.db', directory)).toBe(false);
    expect(isInsideDirectory('D:\\data\\BookKeepAI\\a.db', directory)).toBe(false);
    expect(isInsideDirectory('c:\\data\\bookkeepai\\..\\a.db', directory)).toBe(false);
  });
});

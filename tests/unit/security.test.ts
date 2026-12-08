import { describe, expect, it } from 'vitest';
import { REQUIRED_PRODUCTION_DIRECTIVES, buildContentSecurityPolicy } from '../../src/shared/csp';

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

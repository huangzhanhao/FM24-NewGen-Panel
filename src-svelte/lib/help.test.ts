import { describe, expect, it } from 'vitest';
import { HELP, helpEntries, helpSearchText } from './help';
import type { Lang } from './stores/ui.svelte';

const LANGS: Lang[] = ['zh-CN', 'zh-TW', 'en'];

describe('docs content', () => {
  it('三语条目 id 一一对应且唯一、内容非空（避免切语言后导航错位）', () => {
    for (const tab of ['tutorial', 'faq'] as const) {
      const base = HELP['zh-CN'][tab].map((e) => e.id);
      expect(new Set(base).size).toBe(base.length); // id 唯一（三语同 id，故只查基准语言即可）
      for (const lang of LANGS) {
        expect(HELP[lang][tab].map((e) => e.id)).toEqual(base);
        for (const entry of HELP[lang][tab]) {
          expect(entry.title.trim()).not.toBe('');
          // 摘要可选；写了就必须非空（漏写时条目在列表里只剩标题，且搜索索引少一段正文）
          if (entry.summary !== undefined) expect(entry.summary.trim()).not.toBe('');
          expect(entry.blocks.length).toBeGreaterThan(0);
          expect(helpSearchText(entry).trim()).not.toBe('');
        }
      }
    }
  });

  it('FAQ 覆盖缓存、队列、备份与 AI 生图等高频问题（三语各跑一遍）', () => {
    // 关键词按语言各列一份：只跑 zh-CN 时，繁中/英文漏写 FAQ 仍会通过。
    const KEYS: Record<Lang, string[]> = {
      'zh-CN': ['RTF', '缓存', '队列', '备份', 'AI', 'ComfyUI', 'No Profile', '权限'],
      'zh-TW': ['RTF', '快取', '佇列', '備份', 'AI', 'ComfyUI', 'No Profile', '權限'],
      en: ['RTF', 'cache', 'queue', 'backup', 'AI', 'ComfyUI', 'No Profile', 'permission'],
    };
    for (const lang of LANGS) {
      const text = helpEntries(lang, 'faq')
        .map(helpSearchText)
        .join('\n')
        .toLowerCase();
      for (const key of KEYS[lang]) expect(text).toContain(key.toLowerCase());
    }
  });
});

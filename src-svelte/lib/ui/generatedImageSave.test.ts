/** 另存扩展名（04 §7.9）：对话框的默认文件名与过滤器必须取图片**真实扩展名**。
 *  写死 png 时，服务商返回 jpeg/webp 的图会被过滤器诱导成 .png 落盘，或直接报「源图片已失效」。
 *  纯函数，不碰 DOM / Tauri。 */
import { describe, expect, it, vi } from 'vitest';

// 被测模块顶层引入了对话框、api 与文案：全部替身化，只保留 imageExt 的纯逻辑。
vi.mock('@tauri-apps/plugin-dialog', () => ({ save: vi.fn(), message: vi.fn() }));
vi.mock('../services/api', () => ({ api: { saveGeneratedImage: vi.fn() } }));
vi.mock('./dialog', () => ({ showError: vi.fn() }));
vi.mock('../text', () => ({ t: { gen: { saved: 'saved' }, dialog: { info: 'info' } } }));

import { imageExt } from './generatedImageSave';

describe('imageExt', () => {
  it.each([
    ['a.png', 'png'],
    ['a.PNG', 'png'],
    ['a.jpg', 'jpg'],
    ['a.JPEG', 'jpeg'],
    ['a.webp', 'webp'],
    ['C:/tmp/x y.jpeg', 'jpeg'],
    // 不常见的格式也保留真实扩展名；只有缺失扩展名才退回 png（历史数据都是 png）
    ['a.bmp', 'bmp'],
    ['a.gif', 'gif'],
    ['noext', 'png'],
    ['', 'png'],
    [null, 'png'],
    [undefined, 'png'],
  ])('%s → %s', (path, ext) => {
    expect(imageExt(path as string | null | undefined)).toBe(ext);
  });
});

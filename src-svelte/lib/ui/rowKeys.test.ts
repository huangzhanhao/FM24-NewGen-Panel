/** 行身份键（ui/rowKeys.ts）断言：重复业务 ID 必须能区分行，且分页切片后仍然命中。
 *
 *  钉住的是快照表的「身份两级」模型：UID 管业务（勾选/入队），行键管资源（路径/缩略图/气泡）。
 *  这里最关键的一条是**切片后仍能取到同一个键**——分页 view 是 slice 出来的新数组，
 *  元素引用不变，WeakMap 才成立；若将来有人改成「复制条目对象」，这条会先失败。 */
import { describe, expect, it } from 'vitest';

import { buildRowKeys } from './rowKeys';

const byId = (r: { uid: string }) => r.uid;

describe('buildRowKeys（行身份键）', () => {
  it('无重复：键就是业务 ID 本身（既有行为不变）', () => {
    const rows = [{ uid: 'a' }, { uid: 'b' }];
    const keys = buildRowKeys(rows, byId);
    expect(keys.get(rows[0])).toBe('a');
    expect(keys.get(rows[1])).toBe('b');
  });

  it('重复 ID：首现用原 ID，其后依次加 #n（各行互不相同）', () => {
    const rows = [{ uid: 'x' }, { uid: 'y' }, { uid: 'x' }, { uid: 'x' }];
    const keys = buildRowKeys(rows, byId);
    expect(keys.get(rows[0])).toBe('x');
    expect(keys.get(rows[1])).toBe('y');
    expect(keys.get(rows[2])).toBe('x#2');
    expect(keys.get(rows[3])).toBe('x#3');
    expect(new Set([...rows.map((r) => keys.get(r))]).size).toBe(4); // 按行唯一
  });

  it('分页切片后仍命中：键跟着对象走，不跟着数组位置走', () => {
    const rows = [{ uid: 'x' }, { uid: 'x' }, { uid: 'z' }];
    const keys = buildRowKeys(rows, byId);
    const page2 = rows.slice(1, 3); // 第 2 页
    expect(keys.get(page2[0])).toBe('x#2');
    expect(keys.get(page2[1])).toBe('z');
    const filtered = rows.filter((r) => r.uid === 'x'); // 筛选后的同一批对象
    expect(filtered.map((r) => keys.get(r))).toEqual(['x', 'x#2']);
  });

  it('空/未取到：返回空表，取值得到 undefined（调用方回退到业务 ID）', () => {
    expect(buildRowKeys(null, byId).get({ uid: 'a' })).toBeUndefined();
    expect(buildRowKeys([], byId).get({ uid: 'a' })).toBeUndefined();
  });
});

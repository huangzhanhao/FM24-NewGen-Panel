/**
 * 生成图「另存为」共用动作：结果画廊的「保存」与队列坞缩略图的「保存」是同一段流程
 * （save 对话框 → save_generated_image → 成功提示/失败弹窗）。两处各抄一份就是「改一处漏一处」
 * 的面，收在这里单点（加默认目录/文件名规则时只改这里）。
 * 放 ui/ 层而非 store：本动作含 Tauri 对话框与弹窗 UI，与 dialog.ts 同层（store 不碰 UI）。
 *
 * 【格式】另存只做字节复制、不转码：对话框的默认文件名与过滤器必须取图片的**真实扩展名**。
 * 写死 .png 时，服务商返回 jpeg/webp 的图会被过滤器诱导成 .png 落盘（或直接报「源图片已失效」）。
 */
import { save, message } from "@tauri-apps/plugin-dialog";
import { api } from "../services/api";
import { t } from "../text";
import { showError } from "./dialog";

/** 从图片路径取真实扩展名；只有缺失时才退回 png（历史数据都是 png）。 */
export function imageExt(path?: string | null): string {
  return (/\.([a-z0-9]+)$/i.exec(path ?? "")?.[1] ?? "png").toLowerCase();
}

/** 另存为对话框的默认路径：有归属球员时按当前保存位置设置取落点（与保存并替换/预览同一口径），
 *  取不到（无球员/无当前组/后端失败）才退回仅文件名的旧默认。扩展名仍用图片真实后缀，另存不转码。 */
async function defaultSavePath(imgId: string, ext: string, uid?: string | null): Promise<string> {
  const fallback = `${imgId}.${ext}`;
  if (!uid) return fallback;
  try {
    const p = await api.previewSaveTarget(uid, imgId);
    if (!p.base || !p.rel) return fallback;
    const rel = p.rel.replace(/\.png$/i, `.${ext}`);
    return `${p.base}/${rel}`;
  } catch {
    return fallback;
  }
}

/** 打开另存为对话框（默认用图片真实扩展名）并把生成图写入目标；用户取消返回 false，失败弹窗。
 *  `uid` 可选：传了就让默认路径跟随保存位置设置（正式四段目录 / _generated / 自定义目录）。 */
export async function saveGeneratedImageAs(
  imgId: string,
  path?: string | null,
  uid?: string | null,
): Promise<boolean> {
  const ext = imageExt(path);
  const target = await save({
    defaultPath: await defaultSavePath(imgId, ext, uid),
    filters: [{ name: ext.toUpperCase(), extensions: [ext] }],
  });
  if (!target) return false; // 用户取消
  try {
    await api.saveGeneratedImage(imgId, target);
    await message(t.gen.saved, { title: t.dialog.info });
    return true;
  } catch (e) {
    await showError(e); // 扩展名与实际格式不符时，后端的说明原样弹出
    return false;
  }
}

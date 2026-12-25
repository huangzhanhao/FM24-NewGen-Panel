<!-- SavePathCard · 生成图保存位置：
     两档切换（沿用 .seg3 分段控件，与队列确认方式同款）——
     ① 正式四段目录：标准四包直接写进 `<包>/<种族码>/<肤色码>/<发长码>/<发色码>/`（抽图池）；
     ② 另存到别处：默认 `<包>/_generated/<池或四码>/`（与既有行为一致），也可选择自定义目录。
     选择随 GenSettings 落盘（image_ai.json）；单张保存并替换、批量收尾、落点预览共用后端
     `resolve_save_base` 同一口径。目录行沿用 SetupCard 的只读路径 + 选择按钮形态。 -->
<script lang="ts">
  import { open } from "@tauri-apps/plugin-dialog";
  import Icon from "../../ui/Icon.svelte";
  import { showError } from "../../ui/dialog";
  import { pinScrollEnd } from "../../ui/actions";
  import { tip } from "../../stores/app.svelte";
  import { imageaiStore, updateSaveSettings } from "../../stores/imageai.svelte";
  import { t } from "../../text";
  import type { SaveMode } from "../../types";

  const mode = $derived(imageaiStore.saveMode);
  const customDir = $derived(imageaiStore.customSaveDir);
  const disabled = $derived(!imageaiStore.config);

  async function setMode(next: SaveMode) {
    if (next === mode) return;
    try {
      await updateSaveSettings({ saveMode: next });
    } catch (e) {
      await showError(e);
    }
  }

  async function pickDir() {
    try {
      const picked = await open({
        directory: true,
        multiple: false,
        defaultPath: customDir || undefined,
        title: t.gen.savePath.chooseDirTitle,
      });
      if (typeof picked !== "string") return; // 用户取消
      await updateSaveSettings({ customSaveDir: picked });
    } catch (e) {
      await showError(e);
    }
  }

  async function clearDir() {
    try {
      await updateSaveSettings({ customSaveDir: "" });
    } catch (e) {
      await showError(e);
    }
  }
</script>

<section class="pcard save-path-card">
  <div class="pcard-h">
    <span>{t.gen.savePath.title}</span>
  </div>
  <div class="sp-body">
    <div class="seg3" role="group" aria-label={t.gen.savePath.aria}>
      <button
        type="button"
        class:active={mode === "formal"}
        disabled={disabled}
        onclick={() => void setMode("formal")}>{t.gen.savePath.formal}</button
      >
      <button
        type="button"
        class:active={mode === "generated"}
        disabled={disabled}
        onclick={() => void setMode("generated")}>{t.gen.savePath.elsewhere}</button
      >
    </div>
    {#if mode === "formal"}
      <p class="hint">{t.gen.savePath.formalHint}</p>
    {:else}
      <div class="sp-dir-row">
        <span class="sp-label">{t.gen.savePath.dirLabel}</span>
        <div class="input-wrap">
          <Icon name="folder" />
          <input
            id="ig-save-dir"
            type="text"
            readonly
            value={customDir}
            placeholder={t.gen.savePath.dirPlaceholder}
            use:tip={customDir || t.gen.savePath.dirPlaceholder}
            use:pinScrollEnd={customDir}
          />
        </div>
        <button class="btn sm" disabled={disabled} onclick={() => void pickDir()}
          >{t.gen.savePath.chooseDir}</button
        >
        {#if customDir}
          <button
            class="btn sm"
            disabled={disabled}
            use:tip={t.gen.savePath.clearDirTitle}
            onclick={() => void clearDir()}>{t.gen.savePath.clearDir}</button
          >
        {/if}
      </div>
      <p class="hint">{customDir ? t.gen.savePath.customHint : t.gen.savePath.generatedHint}</p>
    {/if}
  </div>
</section>

<style>
  .sp-body {
    display: flex;
    flex-direction: column;
    gap: var(--sp-3);
    min-width: 0;
  }
  .sp-dir-row {
    display: flex;
    align-items: center;
    gap: var(--sp-3);
    min-width: 0;
  }
  .sp-label {
    flex: none;
    font-size: var(--fs-sm);
    color: var(--text-2);
    white-space: nowrap;
  }
  .sp-dir-row .input-wrap {
    flex: 1;
    min-width: 0;
  }
  .sp-dir-row input {
    width: 100%;
    min-width: 0;
  }
  .sp-dir-row .btn {
    flex: none;
  }
  .hint {
    margin: 0;
    font-size: var(--fs-xs);
    color: var(--text-3);
    line-height: 1.6;
    overflow-wrap: anywhere;
  }
</style>

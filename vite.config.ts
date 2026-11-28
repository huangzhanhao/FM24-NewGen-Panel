import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

export default defineConfig({
  plugins: [svelte()],
  clearScreen: false, // 保留 Rust 编译输出
  server: {
    // 1420 是 Tauri 模板惯用端口，与 tauri.conf.json 的 devUrl 一致；5173 可能被 Windows 端口保留段占用
    port: 1420,
    strictPort: true,
    // data/ 运行时被 WebView2 锁定（监听会 EBUSY）；target/ 是 cargo 产物
    watch: { ignored: ['**/data/**', '**/target/**'] },
  },
  envPrefix: 'TAURI_',
  // Vite 8 打包器为 Rolldown，默认压缩器为 Oxc（不再内置 esbuild），故不指定 minify
  build: { target: 'chrome105', sourcemap: false },
});

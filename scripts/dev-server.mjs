// 开发期统一入口（不再另设包装脚本，启动方式由参数区分）：
//   ① 无参数：`tauri dev` 的 beforeDevCommand 与 VS Code「dev: frontend」任务 —— 确保 1420 上的 Vite 就绪：
//      已是本项目页面 → 复用并退出；被其他服务占用 → 报错退出；空闲 → 前台拉起 `pnpm dev`。
//   ② `tauri` 参数：launch.json「Tauri: dev（日常运行，无调试器）」—— 用本进程托管 `pnpm tauri dev`：
//      应用窗口关掉 → tauri dev 退出 → 本进程随即退出，调试会话不会因集成终端残留而一直「连着」。
//      tauri dev 自己会再以无参数方式调本脚本，由 ① 负责起/复用 Vite。
//
// 之所以要「复用」：Vite 配置了 strictPort，重复启动会直接失败并带崩 tauri dev；
// 之所以要「认页面」：避免把别人的页面加载进应用窗口，或让 devUrl 指向错误内容。
import { spawn } from 'node:child_process';

// 端口是**字面量**，不做环境变量覆盖：tauri.conf.json 的 devUrl 是静态值（写死 1420），
// 所以「只改探测/启动端口」的覆盖永远端到端拼不上——Vite 起在 B、应用却打开 A。
// 真要换端口，三处一起改（本文件、vite.config.ts 的 server.port、tauri.conf.json 的 devUrl）。
const PORT = 1420;
const URL = `http://localhost:${PORT}/`;

/** 以 shell 方式拉起整条命令。
 *  【为什么是单字符串】Windows 上 pnpm 只有 .cmd 垫片：spawn('pnpm') 是 ENOENT，
 *  无 shell 的 spawn('pnpm.cmd') 是 EINVAL（Node 对 .cmd/.bat 的安全限制）。而「参数数组 +
 *  shell」会触发 DEP0190（参数只拼接、不转义）。这里命令都是常量字面量，整条传给 shell 即可。
 *  【为何不设 detached】POSIX 下它会 setsid 让子进程失去控制终端，而 Vite 会读 stdin 绑定
 *  快捷键、stdio 又是 inherit；跨会话读 TTY 可能得到 EIO/SIGTTIN。保持同组才能真正兼容终端交互。 */
function launch(command) {
  return spawn(command, { stdio: 'inherit', shell: true });
}

/** 终止子进程；返回 Promise，**等清理真正结束**才 resolve。
 *  【Windows 要树杀】child.kill() 只结束直接子进程——shell: true 时那是 cmd.exe，pnpm、vite、
 *  cargo 等孙进程会变成孤儿（实测：只杀 cmd.exe 后 node.exe 仍存活），继续占着 target/ 构建锁
 *  或 dev 端口。故用 taskkill /T 按父子链清理。
 *  【为什么要等】taskkill 本身是另一个进程：不等它就 process.exit()，杀到一半的树会留下孤儿，
 *  下次 `tauri dev` 就撞上 EADDRINUSE 或构建锁。
 *  【POSIX 直接 kill】子进程与终端同组，Ctrl+C 时系统已把 SIGINT 发给整组；要按组补杀就得
 *  detached，那会破坏上面的终端交互。此处保持原行为，不为理论上的残留引入实际回归。 */
function killTree(child, signal) {
  if (!child.pid || child.exitCode !== null || child.signalCode !== null) return Promise.resolve();
  if (process.platform === 'win32') {
    return new Promise((resolve) => {
      const killer = spawn('taskkill', ['/PID', String(child.pid), '/T', '/F'], { stdio: 'ignore' });
      // 成功、失败都算「清理尝试结束」：taskkill 不在 PATH 时 error 也要放行，不能把父进程挂住。
      killer.on('exit', () => resolve());
      killer.on('error', () => resolve());
    });
  }
  child.kill(signal);
  return Promise.resolve();
}

/** 托管子进程：信号转交（整棵树）、退出码透传。 */
function supervise(child) {
  // 本进程是否因收到信号而在收尾：决定「子进程被信号终止」算主动收尾还是异常。
  let forwarded = false;
  let killing = null;
  for (const sig of ['SIGINT', 'SIGTERM']) {
    process.on(sig, () => {
      forwarded = true;
      killing = killTree(child, sig);
    });
  }
  child.on('error', (e) => {
    console.error(`启动子进程失败：${e.message}`);
    process.exit(1);
  });
  child.on('exit', (code, signal) => {
    // 有退出码 → 原样透传（编译失败、测试失败都要能被调用方看见）。
    // 被信号终止：我们自己转发的那次（Ctrl+C / 关窗口）按 0 退，别让调试会话标红；
    // 不是我们转发的（外部 kill、OOM 等）按 1 退——谎报成功比标红更糟。
    const status = signal ? (forwarded ? 0 : 1) : (code ?? 0);
    // 树杀还没结束时等它收尾再退，否则清理半途而废会留下孤儿进程。
    if (killing) void killing.finally(() => process.exit(status));
    else process.exit(status);
  });
}

/** fetch 失败链上的全部错误码（双栈回退时底层是 AggregateError）。 */
function errorCodes(e) {
  const parts = [e, e?.cause, ...(Array.isArray(e?.cause?.errors) ? e.cause.errors : [])];
  return parts.map((x) => x?.code).filter((c) => typeof c === 'string');
}

/** 给用户看的失败原因：优先错误码，其次底层错误的正文（非 HTTP 服务只有后者）。 */
function describeError(e) {
  const codes = errorCodes(e);
  if (codes.length) return codes.join(' / ');
  const detail = [e?.cause, ...(Array.isArray(e?.cause?.errors) ? e.cause.errors : [])]
    .map((x) => x?.message)
    .find((m) => typeof m === 'string' && m);
  return detail || e?.message || String(e);
}

/**
 * 探测端口状态：'ours' = 本项目 Vite；'busy' = 被占用或不可判定；'free' = 空闲。
 * 【只有 ECONNREFUSED 能证明空闲】超时、非 HTTP 服务（TLS 握手失败等）同样让 fetch 抛错，
 * 若一律当成空闲，就会误起第二个 Vite、再由 strictPort 以 EADDRINUSE 失败——错误还指向端口
 * 而不是真实原因。同理，拿到响应头后正文读取失败只是「占用但读不到」，不能反推成空闲。
 */
async function probe() {
  let res;
  try {
    res = await fetch(URL, { signal: AbortSignal.timeout(1500) });
  } catch (e) {
    const codes = errorCodes(e);
    // 只有「所有尝试过的地址都被拒绝」才能证明端口空闲；只要有一个不是拒绝，就按占用处理。
    if (codes.length > 0 && codes.every((c) => c === 'ECONNREFUSED')) return { state: 'free' };
    return { state: 'busy', why: `连接失败（${describeError(e)}）` };
  }
  let html;
  try {
    html = await res.text();
  } catch (e) {
    return { state: 'busy', why: `有 HTTP 响应但正文读取失败（${describeError(e)}）` };
  }
  return html.includes('/src-svelte/main.ts')
    ? { state: 'ours' }
    : { state: 'busy', why: `HTTP ${res.status}，返回的不是本项目页面` };
}

if (process.argv.includes('tauri')) {
  // ② 桌面应用托管模式：应用窗口退出即结束本进程。
  supervise(launch('pnpm tauri dev'));
} else {
  // ① Vite 就绪模式。
  const reached = await probe();

  if (reached.state === 'ours') {
    console.log(`- vite dev server already running at ${URL}, reusing it`);
    process.exit(0);
  }

  if (reached.state === 'busy') {
    console.error(
      `- 无法复用 ${URL}：${reached.why}。\n` +
        `  请先关闭占用 ${PORT} 的进程。若要换端口，三处须一起改：本文件的 PORT、` +
        `vite.config.ts 的 server.port、tauri.conf.json 的 devUrl。`,
    );
    process.exit(1);
  }

  supervise(launch('pnpm dev'));
}

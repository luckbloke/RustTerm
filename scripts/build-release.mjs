#!/usr/bin/env node
/**
 * 生产构建入口：npm run build:release [-- <tauri 参数>]
 *
 * 除了调用 `tauri build`，它还负责把 TMP/TEMP 指到项目内的 .build-tmp 目录。
 *
 * 为什么需要这一步：Windows 上 MSVC 的 lib.exe / link.exe 会在 %TEMP% 里创建
 * lnk{GUID}.tmp 之类的临时文件。当系统盘的 Temp 目录被第三方安全软件
 * （360 安全卫士、腾讯电脑管家等）的文件过滤驱动拦下时，工具建不出临时文件，
 * 构建会以 `LNK1104 ... Temp\lnk{...}.tmp` / 退出码 1104 中断，而且报错点在
 * 哪个依赖上完全是随机的（本项目最早出现在 aws-lc-sys 的 C 归档步骤）。
 * 换到项目所在盘的可写目录即可绕开，详见 README「构建报 LNK1104」一节。
 *
 * 用 RUSTTERM_BUILD_TMP 可以指定别的位置，例如：
 *   $env:RUSTTERM_BUILD_TMP = 'D:\build-tmp'; npm run build:release
 */
import { spawn } from 'node:child_process';
import { mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const buildTmp = resolve(process.env.RUSTTERM_BUILD_TMP || join(root, '.build-tmp'));
mkdirSync(buildTmp, { recursive: true });

// 额外参数原样转给 tauri，例如 npm run build:release -- --bundles msi
const passthrough = process.argv.slice(2);
const env = { ...process.env, TEMP: buildTmp, TMP: buildTmp, TMPDIR: buildTmp };
const cli = join(root, 'node_modules', '@tauri-apps', 'cli', 'tauri.js');

console.log(`[build:release] 临时目录 -> ${buildTmp}`);
if (process.platform === 'win32'
  && buildTmp.slice(0, 2).toLowerCase() === resolve(tmpdir()).slice(0, 2).toLowerCase()) {
  console.log('[build:release] 提示：该目录与系统临时目录同盘，若仍报 LNK1104，'
    + '请用 RUSTTERM_BUILD_TMP 指到其它盘。');
}

// 直接用 node 跑 tauri CLI：不用 shell，Windows 上也不依赖 npm.cmd 的批处理解析
const child = spawn(process.execPath, [cli, 'build', ...passthrough], {
  cwd: root,
  env,
  stdio: 'inherit',
});

child.on('error', (err) => {
  console.error(`[build:release] 无法启动 tauri CLI：${err.message}`);
  process.exit(1);
});

child.on('exit', (code, signal) => {
  if (signal) {
    console.error(`[build:release] tauri build 被 ${signal} 终止`);
    process.exit(1);
  }
  process.exit(code ?? 1);
});

import { execFileSync } from 'node:child_process';
import { homedir } from 'node:os';
import { join } from 'node:path';

const target = process.env.TAURI_ENV_TARGET_TRIPLE;
if (!target?.includes('-linux-')) throw new Error('Expected a Linux bundle target');

// Use Cargo's actual artifact path, including custom target directories.
const output = execFileSync('cargo', [
  'build', '--locked', '--release', '--target', target,
  '-p', 'zephyr-service', '--bin', 'zephyr-service', '--message-format=json-render-diagnostics',
], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'], maxBuffer: 16 * 1024 * 1024 });
const binary = output.trim().split('\n').map(line => JSON.parse(line)).find(event =>
  event.reason === 'compiler-artifact' && event.target.name === 'zephyr-service' && event.executable
);
if (!binary) throw new Error('Missing zephyr-service build artifact');
const cache = process.env.XDG_CACHE_HOME || join(homedir(), '.cache');
execFileSync('install', ['-Dm755', binary.executable, 'src-tauri/bundled/zephyr-service.bin']);
execFileSync('install', ['-Dm755', '../../scripts/linuxdeploy-plugin-gtk.sh',
  join(cache, 'tauri/linuxdeploy-plugin-gtk.sh')]);

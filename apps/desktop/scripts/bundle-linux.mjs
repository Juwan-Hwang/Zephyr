import { execFileSync } from 'node:child_process';
import { accessSync, constants, statSync } from 'node:fs';
import { homedir } from 'node:os';
import { delimiter, isAbsolute, join, resolve } from 'node:path';

const target = process.env.TAURI_ENV_TARGET_TRIPLE;
if (!target?.includes('-linux-')) throw new Error('Expected a Linux bundle target');

// Preserve the builder's toolchain order without implicitly searching the working directory.
function executable(command, fallbacks = []) {
  const candidates = command.includes('/')
    ? [resolve(command)]
    : (process.env.PATH ?? '/usr/bin:/bin').split(delimiter).filter(isAbsolute)
        .map(dir => join(dir, command)).concat(fallbacks);
  for (const path of candidates) {
    try {
      accessSync(path, constants.X_OK);
      if (statSync(path).isFile()) return path;
    } catch {
      // An inaccessible PATH entry does not preclude a later executable.
    }
  }
  throw new Error(`Cannot find executable: ${command}`);
}

const rustupCargo = join(process.env.CARGO_HOME || join(homedir(), '.cargo'), 'bin/cargo');
const cargo = process.env.CARGO
  ? executable(process.env.CARGO)
  : executable('cargo', [resolve(rustupCargo), '/usr/bin/cargo']);
const install = executable('install', ['/usr/bin/install']);

// Use Cargo's actual artifact path, including custom target directories.
const output = execFileSync(cargo, [
  'build', '--locked', '--release', '--target', target,
  '-p', 'zephyr-service', '--bin', 'zephyr-service', '--message-format=json-render-diagnostics',
], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'], maxBuffer: 16 * 1024 * 1024 });
const binary = output.trim().split('\n').map(line => JSON.parse(line)).find(event =>
  event.reason === 'compiler-artifact' && event.target.name === 'zephyr-service' && event.executable
);
if (!binary) throw new Error('Missing zephyr-service build artifact');
const cache = process.env.XDG_CACHE_HOME || join(homedir(), '.cache');
execFileSync(install, ['-Dm755', '--', binary.executable, 'src-tauri/bundled/zephyr-service.bin']);
execFileSync(install, ['-Dm755', '--', '../../scripts/linuxdeploy-plugin-gtk.sh',
  join(cache, 'tauri/linuxdeploy-plugin-gtk.sh')]);

// @vitest-environment node
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';
import { expect, it } from 'vitest';

const hook = fileURLToPath(new URL('../scripts/bundle-linux.mjs', import.meta.url));

it.skipIf(process.platform !== 'linux')('bundles with the selected Cargo and install from PATH', () => {
    const cwd = mkdtempSync(join(tmpdir(), 'zephyr-bundle-'));
    try {
        const bin = join(cwd, 'custom tools');
        mkdirSync(bin);
        const cargo = join(bin, 'cargo');
        const install = join(bin, 'install');
        writeFileSync(cargo, `#!/bin/sh
echo "$0" > calls
echo '{"reason":"compiler-artifact","target":{"name":"zephyr-service"},"executable":"/custom/target/zephyr-service"}'
`, { mode: 0o755 });
        writeFileSync(install, '#!/bin/sh\necho "$0 $*" >> calls\n', { mode: 0o755 });
        const override = join(cwd, 'custom-cargo');
        symlinkSync(cargo, override);
        for (const command of [undefined, 'cargo', override]) {
            execFileSync(process.execPath, [hook], {
                cwd,
                env: { PATH: bin, CARGO: command, HOME: cwd, TAURI_ENV_TARGET_TRIPLE: 'aarch64-unknown-linux-gnu' },
            });
            expect(readFileSync(join(cwd, 'calls'), 'utf8').trim().split('\n')).toEqual([
                command === override ? override : cargo,
                `${install} -Dm755 -- /custom/target/zephyr-service src-tauri/bundled/zephyr-service.bin`,
                `${install} -Dm755 -- ../../scripts/linuxdeploy-plugin-gtk.sh ${cwd}/.cache/tauri/linuxdeploy-plugin-gtk.sh`,
            ]);
        }
    } finally {
        rmSync(cwd, { recursive: true, force: true });
    }
});

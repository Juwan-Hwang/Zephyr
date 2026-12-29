"""Check kernel isolation in production code, including files with inline tests."""
import re
import subprocess
import sys
from pathlib import Path


PATTERN = re.compile(
    r'zephyr-mihomo|sing-box|/configs\?force|"-t",\s*"-f"|check -c|MetaCubeX|'
    r'singbox\s*::|"check"\s*,\s*"-c"|\[\s*"version"\s*,?\s*\]|'
    r'XTLS/Xray-core|xray\.exe|/xray\.app\.|(?:Routing|Stats|Handler)Service/|'
    r'''["']run["']\s*,\s*["']-(?:test|c|config)["']'''
)
# Only rustfmt's top-level test module. Stop at its unindented closing brace
# to keep scanning any production code that follows it in the same file.
TEST_MODULE = re.compile(
    r'^#\[cfg\(test\)\]\n(?:#\[allow\([^\n]*\)\]\n)?mod tests \{\n.*?^\}$', re.M | re.S
)
I18N = 'apps/desktop/src/i18n.js'
LABEL = re.compile(
    r'\s*(?:kernelRunNative|kernelFederation(?:Details)?|kernelNative(?:Started|Failed)|'
    r'subVariants): "(?:[^"\\]|\\.)*",'
)
NAMES = "const kernelNames = new Map([['mihomo', 'Mihomo'], ['sing-box', 'sing-box']]);"


def violations(path, source):
    if path.endswith('.rs'):
        source = TEST_MODULE.sub(lambda m: '\n' * m[0].count('\n'), source)
    labels = source.split('\n') if path == I18N else []
    for hit in PATTERN.finditer(source):
        line = source.count('\n', 0, hit.start()) + 1
        if path == I18N and hit[0] == 'sing-box':
            text = labels[line - 1]
            if text == NAMES or LABEL.fullmatch(text):
                continue
        yield line


def check_guard():
    fixture = '#[cfg(test)]\nmod tests {\n    let name = "sing-box";\n}\n'
    for snippet in ['use zephyr_kernel::singbox\n    ::BuildFeatures;', '["version"]',
                    '["check",\n    "-c", "minimal.json"]', '"-t",\n    "-f"',
                    '["run",\n    "-test", "-c"]', "['run', '-c']", '"xray.exe"',
                    '"https://github.com/XTLS/Xray-core/releases"',
                    '"/xray.app.router.command."', '"RoutingService/GetBalancerInfo"']:
        if list(violations('control.rs', fixture + snippet)) != [5]:
            raise RuntimeError('kernel isolation missed a production item beside tests')
    labels = '    kernelRunNative: "Run sing-box",\n'
    if list(violations(I18N, labels + 'const url = "/configs?force=true";')) != [2]:
        raise RuntimeError('kernel isolation missed implementation in translations')


def main():
    check_guard()
    # Filter candidates in one pass. A failed scan must never pass the gate.
    result = subprocess.run([
        'rg', '-U', '-l', '-0', '-e', PATTERN.pattern,
        'apps/desktop/src-tauri/src', 'apps/desktop/src', 'crates/kernel-install/src',
        '--glob', '!crates/kernel-install/src/tests.rs', '--glob', '!**/*.test.*',
        '--glob', '!**/snapshots/**', '--glob', '!**/testdata/**',
    ], stdout=subprocess.PIPE, text=True, check=False)
    if result.returncode not in (0, 1):
        return result.returncode
    failed = False
    for name in sorted(filter(None, result.stdout.split('\0'))):
        for line in violations(name, Path(name).read_text(encoding='utf-8')):
            print(f'{name}:{line} kernel-specific code outside an adapter', file=sys.stderr)
            failed = True
    return int(failed)


if __name__ == '__main__':
    sys.exit(main())

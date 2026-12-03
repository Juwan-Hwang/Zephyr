"""Layer the film overlay onto a fresh copy of apps/desktop/src in <app_dir>.
Same layering as the 2026-10-23 (v2.5.0) refresh, plus one change for the v2.6 UI:
  * Argon v9 logo files (logo/) replace the repo's (on main they differ only by an ImgBot re-compression)
  * fonts: PingFang SF + JetBrains Mono (from film/fonts) and pf-override.css linked after styles.css
  * demo bootstrap <script> after </head> (Tauri internals proxy) + `await import('./demo/mock-api.js')` at the top of initApp()
  * NEW: demo/mock-api.js is also loaded as a module script before main.js, because the v2.6 UI fetches
    /configs at module load (proxies.js renderProxiesNow) before initApp() runs and caches the failure.
"""
import os, shutil, sys
here = os.path.dirname(os.path.abspath(__file__))
app = sys.argv[1]
film_fonts = os.path.join(here, '..', 'film', 'fonts')
for f in os.listdir(os.path.join(here, 'logo')):
    shutil.copy2(os.path.join(here, 'logo', f), os.path.join(app, f))
shutil.copy2(os.path.join(here, 'pf-override.css'), app)
os.makedirs(os.path.join(app, 'fonts'), exist_ok=True)
for f in ('PingFangSF.ttf', 'jetbrains-mono-latin-400-normal.woff2'):
    shutil.copy2(os.path.join(film_fonts, f), os.path.join(app, 'fonts', f))
shutil.rmtree(os.path.join(app, 'demo'), ignore_errors=True)
shutil.copytree(os.path.join(here, 'demo'), os.path.join(app, 'demo'))

p = os.path.join(app, 'index.html'); s = open(p, encoding='utf-8').read()
css = '<link rel="stylesheet" href="styles.css" />'
assert s.count(css) == 1, 'styles.css link not found once in index.html'
s = s.replace(css, css + '\n    <link rel="stylesheet" href="pf-override.css" />', 1)
main_tag = '<script type="module" src="main.js" defer></script>'
assert s.count(main_tag) == 1, 'main.js script tag not found once in index.html'
s = s.replace(main_tag, '<script type="module" src="demo/mock-api.js"></script>\n    ' + main_tag, 1)
i = s.index('</head>') + len('</head>')
s = s[:i] + '\n\n' + open(os.path.join(here, 'demo-bootstrap.html'), encoding='utf-8').read() + s[i:]
open(p, 'w', encoding='utf-8').write(s)

p = os.path.join(app, 'main.js'); s = open(p, encoding='utf-8').read()
fn = 'async function initApp() {'
assert s.count(fn) == 1, 'initApp() not found once in main.js'
s = s.replace(fn, fn + "\n// Demo API loader\nawait import('./demo/mock-api.js');", 1)
open(p, 'w', encoding='utf-8').write(s)
print('overlay applied to', app)
